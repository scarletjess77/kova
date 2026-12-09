//! A per-server UDP test with no connection state or settings changes.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

use kova_core::model::Protocol;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{MutexGuard, oneshot};
use tokio::time::{Instant, sleep, timeout};

use super::{COMBINED, CoreKind, CorePreference, CoreProcess, Engine, Error, Node, RemoveOnDrop, Result, RuntimeOptions, compat, cores, effective_core, gen_mihomo, gen_xray, nodes_for_profile, runs_clash_config, watch};
use crate::process::LineSink;
use crate::udp_probe::{self, REPLY_TIMEOUT_MS, STUN_ENDPOINT, STUN_HOST, STUN_PORT, UdpTest, UdpTestStatus};

const START_LIMIT: Duration = Duration::from_secs(4);
const DNS_LIMIT: Duration = Duration::from_secs(3);
const USER: &str = kova_core::options::LOCAL_USER;
const DESKTOP_TUN: &str = "Turn off TUN mode before testing UDP. An active TUN connection can route the test through your current server.";
const DESKTOP_DRAIN: &str = "Wait for Kova to finish disconnecting before testing UDP.";
const KILL_SWITCH: &str = "UDP testing is unavailable while the kill switch protects a connection.";

#[derive(Clone, Copy)]
pub(super) enum Interruption {
    Stopped,
    DesktopTun,
    DesktopDrain,
    KillSwitch,
}

impl Interruption {
    fn result(self, endpoint: &str) -> Result<UdpTest> {
        match self {
            Self::DesktopTun => Err(Error::Other(DESKTOP_TUN.into())),
            Self::DesktopDrain => Err(Error::Other(DESKTOP_DRAIN.into())),
            Self::KillSwitch => Err(Error::Other(KILL_SWITCH.into())),
            Self::Stopped => Ok(unavailable(endpoint)),
        }
    }
}

enum Server {
    Clash { profile: String, name: String },
    Generated { node: Box<Node>, core: CoreKind, approved_authorities: bool },
}

impl Server {
    fn core(&self) -> CoreKind {
        match self {
            Self::Clash { .. } => CoreKind::Mihomo,
            Self::Generated { core, .. } => *core,
        }
    }

    fn config(&self, proxy: SocketAddrV4, password: &str, target: SocketAddr, client: SocketAddrV4) -> Option<String> {
        match self {
            Self::Clash { profile, name } => gen_mihomo::udp_test_clash(profile, name, proxy, USER, password, target, client),
            Self::Generated { node, core: CoreKind::Mihomo, .. } => gen_mihomo::udp_test_config(node, proxy, USER, password, target, client),
            Self::Generated { node, core: CoreKind::Xray, approved_authorities } => {
                let opts = RuntimeOptions { approved_xray_authorities: *approved_authorities, ..Default::default() };
                gen_xray::udp_test_config(node, proxy, USER, password, target, client, &opts)
            }
            Self::Generated { core: CoreKind::Shoes, .. } => None,
        }
    }
}

impl Engine {
    /// Probe a saved server, including one in an inactive profile. The destination cannot
    /// be supplied by the UI or a subscription.
    pub async fn test_node_udp(&self, id: &str, name: &str) -> Result<UdpTest> {
        self.test_node_udp_on(id, name, STUN_ENDPOINT, resolve_stun()).await
    }

    async fn test_node_udp_on(
        &self, id: &str, name: &str, endpoint: &str, resolve: impl Future<Output = Result<SocketAddr>>,
    ) -> Result<UdpTest> {
        let mut interruption = self.udp_interrupt.subscribe();
        if let Some(reason) = self.udp_restriction() {
            return reason.result(endpoint);
        }
        let test = self.udp_test.clone().try_lock_owned().map_err(|_| Error::Other("A UDP test is already running".into()))?;
        // A start or restart either cancels this test and waits for it, or publishes
        // its TUN state before releasing the lock.
        if interruption.has_changed().unwrap_or(true) {
            return interruption.borrow_and_update().result(endpoint);
        }
        if let Some(reason) = self.udp_restriction() {
            return reason.result(endpoint);
        }
        if self.settings().core.anti_dpi {
            return Ok(unavailable(endpoint));
        }
        let Some(server) = self.udp_server(id, name)? else { return Ok(unavailable(endpoint)) };
        let bin = cores::binary_path(&self.paths.cores_dir(), server.core());
        if !bin.is_file() {
            return Ok(unavailable(endpoint));
        }
        let target = tokio::select! {
            biased;
            _ = interruption.changed() => return interruption.borrow_and_update().result(endpoint),
            target = resolve => target?,
        };
        let runtime = self.paths.runtime_dir();
        let endpoint = endpoint.to_owned();
        let (caller, cancelled) = oneshot::channel::<()>();
        // Keep cleanup and the lock in the worker if a closing window drops the command.
        // Dropping `caller` tells the worker to stop and reap the child before releasing it.
        let result = tokio::spawn(async move {
            let _test = test;
            run_test(&server, &bin, &runtime, target, &endpoint, interruption, cancelled).await
        }).await;
        drop(caller);
        result.map_err(|_| Error::Other("The UDP test ended unexpectedly".into()))?
    }

    fn udp_restriction(&self) -> Option<Interruption> {
        if self.is_kept_disconnected() {
            return Some(Interruption::Stopped);
        }
        let status = self.status();
        let settings = self.settings();
        if !cfg!(target_os = "android") {
            // A gentle disconnect may still hold the old TUN device after the
            // status and saved settings both show TUN as off.
            if status.draining.is_some() {
                return Some(Interruption::DesktopDrain);
            }
            if status.tun_active || settings.core.tun.enabled && status.busy {
                return Some(Interruption::DesktopTun);
            }
        }
        if self.holding.load(Ordering::Acquire) || settings.kill_switch && (status.running || status.busy) {
            return Some(Interruption::KillSwitch);
        }
        None
    }

    pub(super) async fn pause_udp(&self, reason: Interruption) -> MutexGuard<'_, ()> {
        self.udp_interrupt.send_replace(reason);
        self.udp_test.lock().await
    }

    fn udp_server(&self, id: &str, name: &str) -> Result<Option<Server>> {
        let (nodes, pref, approved_authorities) = if id == COMBINED {
            (self.combined_nodes()?, CorePreference::Auto, false)
        } else {
            let profile = self.profiles.read().unwrap().get(id).cloned().ok_or_else(|| Error::Other("profile not found".into()))?;
            let body = self.profile_content(id)?;
            if runs_clash_config(&profile) {
                // A provider-only server has no inline entry. Do not fetch any provider
                // or let the helper silently select a group member.
                return Ok(Some(Server::Clash { profile: body, name: name.into() }));
            }
            let approved = self.approved_xray_body(&profile, &body);
            (nodes_for_profile(&body, approved)?, effective_core(profile.core), approved)
        };
        let node = nodes.into_iter().find(|n| n.name == name).ok_or_else(|| Error::Other("The server is no longer in this profile".into()))?;
        if matches!(node.protocol, Protocol::Http { .. } | Protocol::Naive { .. }) {
            return Ok(None);
        }
        let plan = compat::plan(std::slice::from_ref(&node), pref);
        if !plan.dropped.is_empty() || !plan.shoes.is_empty() {
            return Ok(None);
        }
        let core = if plan.needs_sidecar() { CoreKind::Xray } else { plan.front };
        // Xray's outbound generator cannot carry over Mihomo's UDP opt-out or reproduce
        // a per-launch insecure TLS pin without an extra network probe.
        if core == CoreKind::Xray && (!node.udp || node.tls.as_ref().is_some_and(|tls| tls.insecure && tls.pin.is_none() && tls.reality.is_none())) {
            return Ok(None);
        }
        Ok(Some(Server::Generated { node: Box::new(node), core, approved_authorities }))
    }
}

fn unavailable(endpoint: &str) -> UdpTest {
    UdpTest { endpoint: endpoint.into(), status: UdpTestStatus::Unsupported, sent: 0, received: 0, latency_ms: None, timeout_ms: REPLY_TIMEOUT_MS }
}

async fn resolve_stun() -> Result<SocketAddr> {
    let hosts = timeout(DNS_LIMIT, tokio::net::lookup_host((STUN_HOST, STUN_PORT)))
        .await
        .ok()
        .and_then(std::result::Result::ok)
        .ok_or_else(|| Error::Other("Could not resolve the UDP test endpoint".into()))?;
    hosts.map(|address| SocketAddr::new(address.ip().to_canonical(), STUN_PORT))
        .filter(|address| public_stun_ip(address.ip()))
        .min_by_key(SocketAddr::is_ipv6)
        .ok_or_else(|| Error::Other("The UDP test endpoint resolved to a local or virtual address. The test needs a public address".into()))
}

fn public_stun_ip(ip: IpAddr) -> bool {
    if !kova_core::smart::is_public_ip(ip) {
        return false;
    }
    // Exclude special ranges that the smart-routing heuristic can pass. In particular,
    // a 6to4 address can encode an IPv4 destination this probe would refuse directly.
    match ip {
        IpAddr::V4(ip) => !ip.octets().starts_with(&[192, 88, 99]),
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            let second = ip.segments()[1];
            first != 0x2002 && first != 0x3fff && !(first == 0x2001 && second < 0x0200)
        }
    }
}

fn bind_probe_socket() -> Result<UdpSocket> {
    let socket = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::DGRAM, Some(socket2::Protocol::UDP))?;
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawSocket;
        use windows_sys::Win32::Networking::WinSock::{SO_EXCLUSIVEADDRUSE, SOCKET_ERROR, SOL_SOCKET, WSAGetLastError, setsockopt};

        let enabled = 1i32.to_ne_bytes();
        // SAFETY: the socket is open and the option value is a WinSock BOOL.
        let result = unsafe {
            setsockopt(socket.as_raw_socket() as _, SOL_SOCKET, SO_EXCLUSIVEADDRUSE, enabled.as_ptr(), enabled.len() as i32)
        };
        if result == SOCKET_ERROR {
            // SAFETY: WSAGetLastError has no preconditions.
            return Err(std::io::Error::from_raw_os_error(unsafe { WSAGetLastError() }).into());
        }
    }
    socket.bind(&SocketAddr::from((Ipv4Addr::LOCALHOST, 0)).into())?;
    socket.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(socket.into())?)
}

/// Keep each rejected TCP port reserved until we've found one also free for UDP.
fn test_port() -> Result<SocketAddrV4> {
    let mut reserved = Vec::new();
    for _ in 0..32 {
        let tcp = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let port = tcp.local_addr()?.port();
        if std::net::UdpSocket::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            return Ok(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port));
        }
        reserved.push(tcp);
    }
    Err(Error::Other("Could not find a local port for the UDP test".into()))
}

fn ready_signal(kind: CoreKind, proxy: SocketAddrV4) -> (Arc<AtomicBool>, LineSink) {
    let ready = Arc::new(AtomicBool::new(false));
    let written = Arc::clone(&ready);
    let mihomo = format!("SOCKS proxy listening at: {proxy}");
    let mihomo_quoted = format!("{mihomo}\"");
    let sink = Arc::new(move |_: &str, line: &str| {
        let line = line.trim();
        let bound = match kind {
            CoreKind::Mihomo => line.ends_with(&mihomo) || line.ends_with(&mihomo_quoted),
            CoreKind::Xray => line.split_once("[Warning] core: Xray ").is_some_and(|(_, detail)| {
                detail.strip_suffix(" started").is_some_and(|version| {
                    !version.is_empty() && version.bytes().all(|c| c.is_ascii_digit() || c == b'.')
                })
            }),
            CoreKind::Shoes => false,
        };
        if bound {
            written.store(true, Ordering::Release);
        }
    });
    (ready, sink)
}

async fn listener_ready(core: &mut CoreProcess, proxy: SocketAddrV4, ready: &AtomicBool) -> Result<TcpStream> {
    let deadline = Instant::now() + START_LIMIT;
    while Instant::now() < deadline {
        if core.exited().is_some() {
            break;
        }
        if ready.load(Ordering::Acquire)
            && let Ok(Ok(tcp)) = timeout(Duration::from_millis(150), TcpStream::connect(proxy)).await
            && core.exited().is_none()
        {
            #[cfg(windows)]
            if !core.id().is_some_and(|pid| super::listener_pid((*proxy.ip()).into(), proxy.port()) == Some(pid)) {
                break;
            }
            return Ok(tcp);
        }
        sleep(Duration::from_millis(50)).await;
    }
    // Core messages can include values from the profile.
    Err(Error::Core("Could not start the UDP test listener".into()))
}

#[cfg(windows)]
fn udp_relay_owned_by(relay: SocketAddrV4, pid: u32) -> bool {
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedUdpTable, UDP_TABLE_OWNER_PID};
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    let Some(table) = super::socket_owner_table(|ptr, size| {
        // SAFETY: ptr is null for a size query or points to size writable bytes.
        unsafe { GetExtendedUdpTable(ptr, size, 0, u32::from(AF_INET), UDP_TABLE_OWNER_PID, 0) }
    }) else { return false };

    let ip = u32::from_ne_bytes(relay.ip().octets());
    let mut owned = false;
    // MIB_UDPROW_OWNER_PID contains three DWORDs: local address, port and PID.
    for &[addr, port, owner] in table[1..].as_chunks::<3>().0.iter().take(table[0] as usize) {
        if u16::from_be(port as u16) != relay.port() || (addr != ip && addr != 0) {
            continue;
        }
        if owner != pid {
            return false;
        }
        owned |= addr == ip;
    }
    owned
}

fn validate_relay(kind: CoreKind, core: &mut CoreProcess, proxy: SocketAddrV4, relay: SocketAddrV4) -> bool {
    #[cfg(windows)]
    if !core.id().is_some_and(|pid| udp_relay_owned_by(relay, pid)) {
        return false;
    }
    if core.exited().is_some() {
        return false;
    }
    match kind {
        CoreKind::Mihomo => relay == proxy,
        // Xray binds a new loopback UDP socket inside the authenticated association.
        CoreKind::Xray => true,
        CoreKind::Shoes => false,
    }
}

async fn run_test(
    server: &Server, bin: &Path, runtime: &Path, target: SocketAddr, endpoint: &str,
    mut interruption: watch::Receiver<Interruption>, mut cancelled: oneshot::Receiver<()>,
) -> Result<UdpTest> {
    let udp = bind_probe_socket()?;
    let SocketAddr::V4(client) = udp.local_addr()? else { return Ok(unavailable(endpoint)) };
    let proxy = test_port()?;
    let password = uuid::Uuid::new_v4().simple().to_string();
    let Some(config) = server.config(proxy, &password, target, client) else { return Ok(unavailable(endpoint)) };
    if interruption.has_changed().unwrap_or(true) {
        return interruption.borrow_and_update().result(endpoint);
    }
    if !matches!(cancelled.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        return Ok(unavailable(endpoint));
    }

    let kind = server.core();
    let (mut core, ready, _scratch) = start_test_core(kind, bin, runtime, proxy, &config)?;
    let result = tokio::select! {
        biased;
        _ = interruption.changed() => interruption.borrow_and_update().result(endpoint),
        _ = &mut cancelled => Ok(unavailable(endpoint)),
        result = async {
            let tcp = listener_ready(&mut core, proxy, &ready).await?;
            udp_probe::probe(tcp, proxy, USER, &password, target, endpoint, &udp, |relay| {
                validate_relay(kind, &mut core, proxy, relay)
            }).await
        } => result,
    };
    core.kill_and_reap().await?;
    drop(udp);
    result
}

fn start_test_core(
    core: CoreKind, bin: &Path, runtime: &Path, proxy: SocketAddrV4, config: &str,
) -> Result<(CoreProcess, Arc<AtomicBool>, RemoveOnDrop)> {
    let scratch = RemoveOnDrop(crate::store::temp_path(&runtime.join("udp-test")));
    std::fs::create_dir(&scratch.0)?;
    let path = scratch.0.join(if core == CoreKind::Mihomo { "probe.yaml" } else { "probe.json" });
    std::fs::write(&path, config)?;
    let file = path.to_string_lossy();
    let home = scratch.0.to_string_lossy();
    let (name, args): (&str, &[&str]) = match core {
        CoreKind::Mihomo => ("mihomo", &["-d", &home, "-f", &file]),
        CoreKind::Xray => ("xray", &["run", "-c", &file]),
        CoreKind::Shoes => return Err(Error::Other("This core cannot run the UDP test".into())),
    };
    let (ready, sink) = ready_signal(core, proxy);
    let process = CoreProcess::spawn(name, bin, args, &scratch.0, &[], sink)?;
    Ok((process, ready, scratch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::AbortOnDrop;
    use serde_json::json;
    use std::sync::atomic::AtomicU32;
    use tokio::net::TcpListener;

    #[test]
    fn stun_target_rejects_non_public_addresses() {
        for ip in ["127.0.0.1", "::ffff:127.0.0.1", "198.18.0.1", "192.88.99.1", "2002:7f00:1::1", "2001:0::1", "3fff::1", "fe80::1"] {
            assert!(!public_stun_ip(ip.parse::<IpAddr>().unwrap().to_canonical()), "{ip}");
        }
        for ip in ["1.1.1.1", "::ffff:1.1.1.1", "2606:4700::1111"] {
            assert!(public_stun_ip(ip.parse::<IpAddr>().unwrap().to_canonical()), "{ip}");
        }
    }

    #[test]
    fn raw_udp_test_refuses_unsupported_and_file_backed_clash_options() {
        let proxy = "127.0.0.1:12345".parse().unwrap();
        let target = "127.0.0.1:3478".parse().unwrap();
        let client = "127.0.0.1:12346".parse().unwrap();
        let fixture = "proxies:\n  - {name: Test, server: localhost, port: 1080, udp: true, ";
        for fields in [
            "type: ssh, private-key: test.pem",
            "type: socks5, ca: test.pem",
            "type: ss, cipher: aes-128-gcm, password: local, plugin: v2ray-plugin, plugin-opts: {tls: true, certificate: test.pem}",
            "type: socks5, dialer-proxy: unresolved",
        ] {
            let raw = format!("{fixture}{fields}}}\n");
            assert!(gen_mihomo::udp_test_clash(&raw, "Test", proxy, USER, "password", target, client).is_none());
        }
        let raw = format!("{fixture}type: socks5, username: local, password: inline}}\n");
        let config = gen_mihomo::udp_test_clash(&raw, "Test", proxy, USER, "password", target, client).unwrap();
        let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(&config).unwrap();
        assert_eq!(config["proxies"][0]["password"].as_str(), Some("inline"));
    }

    #[tokio::test]
    async fn udp_checks_tun_and_kill_switch_before_resolving() {
        let data = tempfile::tempdir().unwrap();
        let engine = Engine::new(data.path()).unwrap();
        if !cfg!(target_os = "android") {
            engine.set_status(|status| status.tun_active = true);
            let error = engine.test_node_udp("unused", "unused").await.unwrap_err();
            assert_eq!(error.to_string(), DESKTOP_TUN);
            engine.set_status(|status| {
                status.tun_active = false;
                status.busy = true;
            });
            engine.settings.write().unwrap().core.tun.enabled = true;
            let error = engine.test_node_udp("unused", "unused").await.unwrap_err();
            assert_eq!(error.to_string(), DESKTOP_TUN);
        }

        engine.settings.write().unwrap().core.tun.enabled = false;
        engine.settings.write().unwrap().kill_switch = true;
        for (running, busy) in [(true, false), (false, true)] {
            engine.set_status(|status| {
                status.running = running;
                status.busy = busy;
            });
            let error = engine.test_node_udp("unused", "unused").await.unwrap_err();
            assert_eq!(error.to_string(), KILL_SWITCH);
        }
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn udp_rejects_all_desktop_drains_with_tun_turned_off() {
        let data = tempfile::tempdir().unwrap();
        let engine = Engine::new(data.path()).unwrap();
        engine.settings.write().unwrap().core.tun.enabled = false;
        for open in [0, 1] {
            engine.set_status(|status| status.draining = Some(open));
            let error = engine.test_node_udp("unused", "unused").await.unwrap_err();
            assert_eq!(error.to_string(), DESKTOP_DRAIN);
        }
        engine.set_status(|status| status.draining = None);
        assert!(engine.udp_restriction().is_none());
    }

    #[tokio::test]
    async fn keeping_disconnected_interrupts_udp_and_blocks_admission() {
        let data = tempfile::tempdir().unwrap();
        let engine = Engine::new(data.path()).unwrap();
        let mut interruption = engine.udp_interrupt.subscribe();
        let kept = engine.keep_disconnected();
        assert!(interruption.has_changed().unwrap());
        assert!(matches!(*interruption.borrow_and_update(), Interruption::Stopped));

        let result = engine.test_node_udp("unused", "unused").await.unwrap();
        assert_eq!(result.status, UdpTestStatus::Unsupported);
        drop(kept);
        assert!(engine.udp_restriction().is_none());
    }

    /// A loopback STUN responder. Production has no way to set a loopback destination.
    async fn stun_fixture() -> (SocketAddr, Arc<AtomicU32>, AbortOnDrop) {
        let socket = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = socket.local_addr().unwrap();
        let count = Arc::new(AtomicU32::new(0));
        let hits = Arc::clone(&count);
        let task = tokio::spawn(async move {
            let mut request = [0; 128];
            let cookie = [0x21, 0x12, 0xa4, 0x42];
            while let Ok((20, SocketAddr::V4(peer))) = socket.recv_from(&mut request).await {
                assert_eq!(&request[..8], &[0, 1, 0, 0, 0x21, 0x12, 0xa4, 0x42]);
                hits.fetch_add(1, Ordering::Relaxed);
                let mut reply = [0; 32];
                reply[..4].copy_from_slice(&[1, 1, 0, 12]);
                reply[4..20].copy_from_slice(&request[4..20]);
                reply[20..26].copy_from_slice(&[0, 0x20, 0, 8, 0, 1]);
                reply[26..28].copy_from_slice(&(peer.port() ^ 0x2112).to_be_bytes());
                for (offset, (ip, mask)) in peer.ip().octets().into_iter().zip(cookie).enumerate() {
                    reply[28 + offset] = ip ^ mask;
                }
                socket.send_to(&reply, peer).await.unwrap();
            }
        });
        (addr, count, AbortOnDrop(Some(task.abort_handle())))
    }

    /// Count connections to the selected upstream independently of the STUN endpoint.
    async fn recording_upstream(server: SocketAddrV4) -> (u16, Arc<AtomicU32>, AbortOnDrop) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let count = Arc::new(AtomicU32::new(0));
        let hits = Arc::clone(&count);
        let task = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                hits.fetch_add(1, Ordering::Relaxed);
                tokio::spawn(async move {
                    if let Ok(mut server) = TcpStream::connect(server).await {
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut server).await;
                    }
                });
            }
        });
        (port, count, AbortOnDrop(Some(task.abort_handle())))
    }

    #[tokio::test]
    #[ignore = "uses the pinned Mihomo and Xray executables in target/test-cores"]
    async fn udp_test_uses_selected_server_and_never_falls_back() {
        let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-cores").canonicalize().unwrap();
        let xray = cores::binary_path(&cache, CoreKind::Xray);
        let fixtures = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir_in(cache.parent().unwrap()).unwrap();
        let stale = data.path().join("runtime").join(".udp-test.0.0.tmp");
        std::fs::create_dir_all(&stale).unwrap();
        std::fs::write(stale.join("probe.json"), "old probe config").unwrap();
        let engine = Engine::new(data.path()).unwrap();
        assert!(!stale.exists(), "Kova must remove stale probe configs on startup");

        let on_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let off_port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let upstream = SocketAddrV4::new(Ipv4Addr::LOCALHOST, on_port.local_addr().unwrap().port());
        let disabled = SocketAddrV4::new(Ipv4Addr::LOCALHOST, off_port.local_addr().unwrap().port());
        let uuid = uuid::Uuid::new_v4();
        let config = fixtures.path().join("vless-server.json");
        std::fs::write(&config, json!({
            "inbounds": [
                { "tag": "udp-on", "protocol": "vless", "listen": "127.0.0.1", "port": upstream.port(),
                    "settings": { "clients": [{ "id": uuid.to_string() }], "decryption": "none" } },
                { "tag": "udp-off", "protocol": "vless", "listen": "127.0.0.1", "port": disabled.port(),
                    "settings": { "clients": [{ "id": uuid.to_string() }], "decryption": "none" } }
            ],
            "outbounds": [
                { "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } },
                { "tag": "deny", "protocol": "blackhole" }
            ],
            "routing": { "rules": [{ "inboundTag": ["udp-off"], "network": "udp", "outboundTag": "deny" }] }
        }).to_string()).unwrap();
        drop((on_port, off_port));
        let (ready, sink) = ready_signal(CoreKind::Xray, upstream);
        let mut upstream_core = CoreProcess::spawn(
            "xray", &xray, &["run", "-c", &config.to_string_lossy()], fixtures.path(), &[], sink,
        ).unwrap();
        drop(listener_ready(&mut upstream_core, upstream, &ready).await.unwrap());
        drop(listener_ready(&mut upstream_core, disabled, &ready).await.unwrap());

        let (target, stun_hits, _stun_task) = stun_fixture().await;
        let endpoint = target.to_string();
        let (node_port, node_hits, _relay_task) = recording_upstream(upstream).await;
        let (blocked_port, blocked_hits, _blocked_relay) = recording_upstream(disabled).await;
        let clash = engine.add_profile(&format!(
            "proxies:\n  - {{ name: UDP on, type: vless, server: 127.0.0.1, port: {node_port}, uuid: {uuid}, udp: true }}\n  - {{ name: UDP off, type: vless, server: 127.0.0.1, port: {node_port}, uuid: {uuid}, udp: false }}\n",
        ), None).await.unwrap();
        let native = engine.add_profile(&format!(
            "vless://{uuid}@127.0.0.1:{node_port}#Enabled\nvless://{uuid}@127.0.0.1:{blocked_port}#Disabled",
        ), None).await.unwrap();
        engine.edit_profile(&native.id, crate::engine::ProfilePatch { core: Some(CorePreference::Xray), ..Default::default() }).await.unwrap();
        // Install only cached executables, after setup so profile validation needn't start
        // a core or load routing data. The engine is disconnected for the entire fixture.
        for core in [CoreKind::Mihomo, CoreKind::Xray] {
            std::fs::hard_link(cores::binary_path(&cache, core), cores::binary_path(&engine.paths.cores_dir(), core)).unwrap();
        }
        let settings = engine.settings();
        let probe = |id, name| engine.test_node_udp_on(id, name, &endpoint, std::future::ready(Ok(target)));
        for (profile, name) in [(&clash, "UDP on"), (&native, "Enabled")] {
            let count = node_hits.load(Ordering::Relaxed);
            let result = probe(&profile.id, name).await.unwrap();
            assert_eq!(result.status, UdpTestStatus::Passed, "{result:?}");
            assert_eq!((result.sent, result.received), (10, 10));
            assert!(result.latency_ms.is_some());
            assert!(node_hits.load(Ordering::Relaxed) > count, "probe never contacted the selected server");
        }

        // Mihomo skips a locally UDP-disabled outbound. Xray connects to the selected
        // server, which discards UDP. A direct fallback would reach this same responder.
        for (profile, name) in [(&clash, "UDP off"), (&native, "Disabled")] {
            let result = probe(&profile.id, name).await.unwrap();
            assert_eq!(result.status, UdpTestStatus::NoReply, "{result:?}");
            assert_eq!((result.sent, result.received), (10, 0));
        }
        assert!(blocked_hits.load(Ordering::Relaxed) > 0, "Xray didn't contact the UDP-disabled server");
        assert_eq!(stun_hits.load(Ordering::Relaxed), 20);

        // These SOCKS associations authenticate normally. Only the bound source port
        // differs from the private port named in the test's configuration.
        let node = kova_core::links::parse_link(&format!("vless://{uuid}@127.0.0.1:{node_port}#fixture")).unwrap();
        for core in [CoreKind::Mihomo, CoreKind::Xray] {
            let server = Server::Generated { node: Box::new(node.clone()), core, approved_authorities: false };
            let bin = cores::binary_path(&engine.paths.cores_dir(), core);
            let expected = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let SocketAddr::V4(expected_addr) = expected.local_addr().unwrap() else { unreachable!() };
            let wrong = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let proxy = test_port().unwrap();
            let config = server.config(proxy, "fixture", target, expected_addr).unwrap();
            let (mut helper, ready, _scratch) = start_test_core(core, &bin, &engine.paths.runtime_dir(), proxy, &config).unwrap();
            let tcp = listener_ready(&mut helper, proxy, &ready).await.unwrap();
            #[cfg(windows)]
            if core == CoreKind::Xray {
                assert!(!validate_relay(core, &mut helper, proxy, expected_addr), "the worker socket belongs to the test process");
            }
            let result = udp_probe::probe(tcp, proxy, USER, "fixture", target, &endpoint, &wrong, |relay| {
                validate_relay(core, &mut helper, proxy, relay)
            }).await.unwrap();
            helper.kill_and_reap().await.unwrap();
            assert_eq!(result.status, UdpTestStatus::NoReply, "{core:?}: {result:?}");

            let other = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let SocketAddr::V4(occupied) = other.local_addr().unwrap() else { unreachable!() };
            let config = server.config(occupied, "fixture", target, expected_addr).unwrap();
            let (mut helper, ready, _scratch) = start_test_core(core, &bin, &engine.paths.runtime_dir(), occupied, &config).unwrap();
            assert!(listener_ready(&mut helper, occupied, &ready).await.is_err(), "{core:?} treated the occupied port as its own");
            assert!(timeout(Duration::from_millis(100), other.accept()).await.is_err());
            helper.kill_and_reap().await.unwrap();
        }
        assert_eq!(stun_hits.load(Ordering::Relaxed), 20);
        assert!(std::fs::read_dir(engine.paths.runtime_dir()).unwrap().next().is_none());
        assert_eq!(engine.settings(), settings);
        assert!(!engine.status().running);

        // Start another local UDP-off probe and stop the isolated engine while its
        // private core is up. The core and config must be gone when stop returns.
        let in_flight = tokio::spawn({
            let engine = engine.clone();
            let endpoint = endpoint.clone();
            let id = clash.id.clone();
            async move { engine.test_node_udp_on(&id, "UDP off", &endpoint, std::future::ready(Ok(target))).await }
        });
        timeout(START_LIMIT, async {
            loop {
                let mut dirs = std::fs::read_dir(engine.paths.runtime_dir()).unwrap();
                if dirs.any(|entry| entry.unwrap().path().join("mihomo.pid").is_file()) {
                    break;
                }
                sleep(Duration::from_millis(10)).await;
            }
        }).await.expect("test core started");
        timeout(Duration::from_secs(3), engine.stop()).await.expect("UDP helper stopped promptly").unwrap();
        assert_eq!(in_flight.await.unwrap().unwrap().status, UdpTestStatus::Unsupported);
        assert!(std::fs::read_dir(engine.paths.runtime_dir()).unwrap().next().is_none());

        engine.holding.store(true, Ordering::Release);
        let error = engine.test_node_udp(&clash.id, "UDP on").await.unwrap_err();
        assert_eq!(error.to_string(), KILL_SWITCH);
        upstream_core.stop().await;
    }
}

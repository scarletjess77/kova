//! Isolated per-server probes with no connection state or settings changes.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::path::Path;
use std::sync::{Arc, atomic::{AtomicBool, Ordering}};
use std::time::Duration;

use kova_core::model::Protocol;
use tokio::net::{TcpStream, UdpSocket};
use tokio::sync::{MutexGuard, mpsc, oneshot};
use tokio::time::{Instant, sleep, timeout};

use super::{COMBINED, CoreKind, CorePreference, CoreProcess, Engine, Error, Node, RemoveOnDrop, Result, RuntimeOptions, compat, cores, effective_core, gen_mihomo, gen_xray, nodes_for_profile, runs_clash_config, watch};
use crate::node_diagnosis::{self, DiagnosisStatus, NodeDiagnosis};
use crate::process::LineSink;
use crate::udp_probe::{self, REPLY_TIMEOUT_MS, STUN_ENDPOINT, STUN_HOST, STUN_PORT, UdpTest, UdpTestStatus};

mod speed;

pub(super) use speed::SpeedRuns;
use crate::NodeSpeed;

const START_LIMIT: Duration = Duration::from_secs(4);
const DNS_LIMIT: Duration = Duration::from_secs(3);
const USER: &str = kova_core::options::LOCAL_USER;
const DESKTOP_TUN: &str = "Turn off TUN mode before testing UDP. An active TUN connection can route the test through your current server.";
const DESKTOP_DRAIN: &str = "Wait for Kova to finish disconnecting before testing UDP.";
const KILL_SWITCH: &str = "UDP testing is unavailable while the kill switch protects a connection.";

#[derive(Clone, Copy)]
pub(super) enum Interruption {
    Busy,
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
            Self::Busy => Err(Error::Other("A UDP test is already running".into())),
            Self::Stopped => Ok(unavailable(endpoint)),
        }
    }
}

enum Server {
    Clash { profile: Arc<str>, name: String },
    Generated { node: Box<Node>, core: CoreKind, approved_authorities: bool },
}

impl Server {
    fn core(&self) -> CoreKind {
        match self {
            Self::Clash { .. } => CoreKind::Mihomo,
            Self::Generated { core, .. } => *core,
        }
    }

    fn diagnosis_config(&self, proxy: SocketAddrV4, password: &str, ip: IpAddr) -> Option<String> {
        match self {
            Self::Clash { profile, name } => gen_mihomo::diagnosis_clash(profile, name, proxy, USER, password, ip),
            Self::Generated { node, core: CoreKind::Mihomo, .. } => gen_mihomo::diagnosis_config(node, proxy, USER, password, ip),
            Self::Generated { node, core: CoreKind::Xray, approved_authorities } => {
                let opts = RuntimeOptions { approved_xray_authorities: *approved_authorities, ..Default::default() };
                gen_xray::diagnosis_config(node, proxy, USER, password, ip, &opts)
            }
            Self::Generated { core: CoreKind::Shoes, .. } => None,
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
        let (test, mut interruption) = match self.begin_probe() {
            Ok(probe) => probe,
            Err(reason) => return reason.result(endpoint),
        };
        if self.settings().core.anti_dpi {
            return Ok(unavailable(endpoint));
        }
        let Some(server) = self.probe_server(id, name, true)? else { return Ok(unavailable(endpoint)) };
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

    fn begin_probe(&self) -> Result<(tokio::sync::OwnedMutexGuard<()>, watch::Receiver<Interruption>), Interruption> {
        let mut interruption = self.udp_interrupt.subscribe();
        if let Some(reason) = self.udp_restriction() {
            return Err(reason);
        }
        let test = self.udp_test.clone().try_lock_owned().map_err(|_| Interruption::Busy)?;
        // A start or restart either cancels this test and waits for it, or publishes
        // its TUN state before releasing the lock.
        if interruption.has_changed().unwrap_or(true) {
            return Err(*interruption.borrow_and_update());
        }
        if let Some(reason) = self.udp_restriction() {
            return Err(reason);
        }
        Ok((test, interruption))
    }

    fn begin_tcp_probe(&self) -> Option<(tokio::sync::OwnedMutexGuard<()>, TcpInterruption)> {
        // Subscribe first so even a short-lived VPN interrupts DNS and the worker.
        let activation = self.tcp_interrupt.subscribe();
        let (lock, shared) = self.begin_probe().ok()?;
        if self.settings().core.anti_dpi || self.has_tun_fd() || self.status().tun_active {
            return None;
        }
        Some((lock, TcpInterruption { shared, activation }))
    }

    /// The command deliberately has no error channel for profile or core messages.
    pub async fn diagnose_node(&self, profile_id: &str, name: &str) -> NodeDiagnosis {
        self.diagnose_node_on(profile_id, name, resolve_diagnosis()).await
    }

    async fn diagnose_node_on(
        &self, profile_id: &str, name: &str, resolve: impl Future<Output = Result<IpAddr, DiagnosisStatus>>,
    ) -> NodeDiagnosis {
        let unavailable = NodeDiagnosis::empty(DiagnosisStatus::Unavailable);
        let Some((test, mut interruption)) = self.begin_tcp_probe() else { return unavailable };
        let Ok(Some(server)) = self.probe_server(profile_id, name, false) else { return unavailable };
        let bin = cores::binary_path(&self.paths.cores_dir(), server.core());
        if !bin.is_file() {
            return unavailable;
        }
        let target = tokio::select! {
            biased;
            _ = interruption.changed() => return unavailable,
            target = resolve => match target {
                Ok(ip) => ip,
                Err(status) => return NodeDiagnosis::empty(status),
            },
        };
        let runtime = self.paths.runtime_dir();
        let (caller, cancelled) = oneshot::channel::<()>();
        let result = tokio::spawn(async move {
            let _test = test;
            run_diagnosis(&server, &bin, &runtime, target, interruption, cancelled).await
        }).await;
        drop(caller);
        result.ok().and_then(Result::ok).unwrap_or(unavailable)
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

    fn probe_profile(&self, id: &str) -> Result<ProbeProfile> {
        if id == COMBINED {
            return Ok(ProbeProfile { nodes: self.combined_nodes()?, pref: CorePreference::Auto, approved: false, clash: None, groups: HashSet::new() });
        }
        let (profile, body) = {
            let profiles = self.profiles.read().unwrap();
            let profile = profiles.get(id).cloned().ok_or_else(|| Error::Other("profile not found".into()))?;
            (profile, self.profile_content(id)?)
        };
        let approved = self.approved_xray_body(&profile, &body);
        let nodes = nodes_for_profile(&body, approved)?;
        let groups = if profile.format == kova_core::subscription::Format::Clash {
            kova_core::clash::groups(&body).into_iter().map(|g| g.name).collect()
        } else {
            HashSet::new()
        };
        let clash = runs_clash_config(&profile).then(|| Arc::<str>::from(body));
        Ok(ProbeProfile { nodes, pref: effective_core(profile.core), approved, clash, groups })
    }

    fn probe_server(&self, id: &str, name: &str, udp: bool) -> Result<Option<Server>> {
        let profile = self.probe_profile(id)?;
        let mut matching = profile.nodes.iter().filter(|n| n.name == name);
        let Some(node) = matching.next() else {
            // Provider-only servers have no saved inline entry. Never fetch a provider.
            if profile.clash.is_some() {
                return Ok(None);
            }
            return Err(Error::Other("The server is no longer in this profile".into()));
        };
        if matching.next().is_some() {
            return Ok(None);
        }
        Ok(profile.server(node).filter(|server| server.can_probe(udp)))
    }

    /// The details and capabilities must describe the same saved server.
    pub fn node_details_with_checks(&self, id: &str, name: &str) -> Result<(crate::NodeDetails, bool, bool)> {
        let profile = self.probe_profile(id)?;
        let mut matching = profile.nodes.iter().filter(|n| n.name == name);
        let node = matching.next().ok_or_else(|| Error::Other(format!("The server \"{name}\" is not in this profile any more")))?;
        let server = profile.server(node).filter(|_| matching.next().is_none());
        let tcp = server.as_ref().is_some_and(|s| s.can_probe(false));
        let udp = server.as_ref().is_some_and(|s| s.can_probe(true));
        Ok((crate::node_details::details(node), tcp, udp))
    }
}

struct ProbeProfile {
    nodes: Vec<Node>,
    pref: CorePreference,
    approved: bool,
    clash: Option<Arc<str>>,
    groups: HashSet<String>,
}

impl ProbeProfile {
    fn server(&self, node: &Node) -> Option<Server> {
        // Compatibility with a running core is broader than isolated probe support.
        // In particular, never infer support from a raw proxy's display label.
        if node.name.trim().is_empty() || self.groups.contains(&node.name) || node.server.trim().is_empty() || node.port == 0 {
            return None;
        }
        if !matches!(node.protocol,
            Protocol::Vless { .. } | Protocol::Vmess { .. } | Protocol::Trojan { .. }
            | Protocol::Shadowsocks { plugin: None, .. } | Protocol::Hysteria2 { .. }
            | Protocol::Tuic { .. } | Protocol::Anytls { .. } | Protocol::Wireguard { .. }
            | Protocol::Socks { .. } | Protocol::XrayOutbound { .. }
        ) {
            return None;
        }
        match &self.clash {
            Some(raw) => Some(Server::Clash { profile: raw.clone(), name: node.name.clone() }),
            None => Server::generated(node.clone(), self.pref, self.approved),
        }
    }
}

impl Server {
    // Exercise the same isolation allowlists as a real probe without DNS, files or sockets.
    // The preview config is discarded. Only boolean capabilities cross the UI boundary.
    fn can_probe(&self, udp: bool) -> bool {
        let proxy = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1080);
        let ip = IpAddr::V4(Ipv4Addr::new(192, 0, 2, 1));
        if udp {
            // Xray's outbound generator cannot carry over Mihomo's UDP opt-out.
            if matches!(self, Self::Generated { core: CoreKind::Xray, node, .. } if !node.udp) {
                return false;
            }
            let client = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1081);
            self.config(proxy, "preview", SocketAddr::new(ip, STUN_PORT), client).is_some()
        } else {
            self.diagnosis_config(proxy, "preview", ip).is_some()
        }
    }

    fn generated(node: Node, pref: CorePreference, approved_authorities: bool) -> Option<Self> {
        let plan = compat::plan(std::slice::from_ref(&node), pref);
        if !plan.dropped.is_empty() || !plan.shoes.is_empty() {
            return None;
        }
        let core = if plan.needs_sidecar() { CoreKind::Xray } else { plan.front };
        // A per-launch insecure TLS pin would need an extra network probe.
        if core == CoreKind::Xray && node.tls.as_ref().is_some_and(|tls| tls.insecure && tls.pin.is_none() && tls.reality.is_none()) {
            return None;
        }
        Some(Self::Generated { node: Box::new(node), core, approved_authorities })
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
        .filter(|address| public_probe_ip(address.ip()))
        .min_by_key(SocketAddr::is_ipv6)
        .ok_or_else(|| Error::Other("The UDP test endpoint resolved to a local or virtual address. The test needs a public address".into()))
}

async fn resolve_diagnosis() -> Result<IpAddr, DiagnosisStatus> {
    let hosts = timeout(DNS_LIMIT, tokio::net::lookup_host((node_diagnosis::HOST, 443))).await
        .map_err(|_| DiagnosisStatus::Timeout)?.map_err(|_| DiagnosisStatus::Dns)?;
    hosts.map(|addr| addr.ip().to_canonical()).filter(|ip| public_probe_ip(*ip))
        .min_by_key(IpAddr::is_ipv6).ok_or(DiagnosisStatus::Unavailable)
}

fn public_probe_ip(ip: IpAddr) -> bool {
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

fn ready_signal(kind: CoreKind, proxy: SocketAddrV4, evidence: Option<mpsc::Sender<DiagnosisStatus>>) -> (Arc<AtomicBool>, LineSink) {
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
        } else if let Some(tx) = &evidence
            && let Some(status) = node_diagnosis::dial_failure(line)
        {
            let _ = tx.try_send(status);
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
    let (mut core, ready, _scratch) = start_test_core(kind, bin, runtime, proxy, &config, None)?;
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

// The core may close the stream before its log reader delivers the dial error.
async fn explain_empty(mut result: NodeDiagnosis, mut evidence: mpsc::Receiver<DiagnosisStatus>) -> NodeDiagnosis {
    if result.bytes == 0 && matches!(result.status, DiagnosisStatus::Failed | DiagnosisStatus::Timeout)
        && let Ok(Some(status)) = timeout(Duration::from_millis(250), evidence.recv()).await
    {
        result.status = status;
    }
    result
}

#[derive(Clone)]
struct TcpInterruption {
    shared: watch::Receiver<Interruption>,
    activation: watch::Receiver<()>,
}

impl TcpInterruption {
    fn stopped(&self) -> bool {
        self.shared.has_changed().unwrap_or(true) || self.activation.has_changed().unwrap_or(true)
    }

    async fn changed(&mut self) {
        tokio::select! {
            _ = self.shared.changed() => (),
            _ = self.activation.changed() => (),
        }
    }
}

async fn run_diagnosis(
    server: &Server, bin: &Path, runtime: &Path, target: IpAddr,
    interruption: TcpInterruption, mut cancelled: oneshot::Receiver<()>,
) -> Result<NodeDiagnosis> {
    let result = run_tcp_probe(server, bin, runtime, target, interruption, &mut cancelled, TcpProbe::Diagnosis).await?;
    Ok(NodeDiagnosis { status: result.status, bytes: result.bytes })
}

enum TcpProbe {
    Diagnosis,
    Speed,
}

async fn run_tcp_probe(
    server: &Server, bin: &Path, runtime: &Path, target: IpAddr,
    mut interruption: TcpInterruption, cancelled: &mut oneshot::Receiver<()>, probe: TcpProbe,
) -> Result<NodeSpeed> {
    let unavailable = NodeSpeed::empty(DiagnosisStatus::Unavailable);
    let proxy = match test_port() {
        Ok(proxy) => proxy,
        Err(_) if matches!(probe, TcpProbe::Speed) => return Ok(unavailable),
        Err(err) => return Err(err),
    };
    let password = uuid::Uuid::new_v4().simple().to_string();
    let Some(config) = server.diagnosis_config(proxy, &password, target) else { return Ok(unavailable) };
    if interruption.stopped() || !matches!(cancelled.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
        return Ok(unavailable);
    }

    let (tx, evidence) = mpsc::channel(1);
    // A setup failure before spawn affects only this server. A failed reap below
    // must stop the batch because the previous child may still be running.
    let (mut core, ready, _scratch) = match start_test_core(server.core(), bin, runtime, proxy, &config, Some(tx)) {
        Ok(started) => started,
        Err(_) if matches!(probe, TcpProbe::Speed) => return Ok(unavailable),
        Err(err) => return Err(err),
    };
    let result = tokio::select! {
        biased;
        _ = interruption.changed() => unavailable,
        _ = cancelled => unavailable,
        result = async {
            let Ok(tcp) = listener_ready(&mut core, proxy, &ready).await else { return unavailable };
            let mut result = match probe {
                TcpProbe::Diagnosis => {
                    let result = node_diagnosis::download(tcp, proxy, &password, target).await;
                    NodeSpeed { status: result.status, bytes: result.bytes, mbps: None }
                }
                TcpProbe::Speed => node_diagnosis::speed(tcp, proxy, &password, target).await,
            };
            if core.exited().is_some() {
                return unavailable;
            }
            let summary = NodeDiagnosis { status: result.status, bytes: result.bytes };
            result.status = explain_empty(summary, evidence).await.status;
            result
        } => result,
    };
    core.kill_and_reap().await?;
    Ok(if interruption.stopped() { unavailable } else { result })
}

fn start_test_core(
    core: CoreKind, bin: &Path, runtime: &Path, proxy: SocketAddrV4, config: &str, evidence: Option<mpsc::Sender<DiagnosisStatus>>,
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
    let (ready, sink) = ready_signal(core, proxy, evidence);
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
            assert!(!public_probe_ip(ip.parse::<IpAddr>().unwrap().to_canonical()), "{ip}");
        }
        for ip in ["1.1.1.1", "::ffff:1.1.1.1", "2606:4700::1111"] {
            assert!(public_probe_ip(ip.parse::<IpAddr>().unwrap().to_canonical()), "{ip}");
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
            assert!(gen_mihomo::diagnosis_clash(&raw, "Test", proxy, USER, "password", target.ip()).is_none());
        }
        let raw = format!("{fixture}type: socks5, username: local, password: inline}}\n");
        let config = gen_mihomo::udp_test_clash(&raw, "Test", proxy, USER, "password", target, client).unwrap();
        let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(&config).unwrap();
        assert_eq!(config["proxies"][0]["password"].as_str(), Some("inline"));
    }

    #[test]
    fn diagnosis_only_routes_tcp_to_the_checked_address_through_one_saved_server() {
        let proxy = "127.0.0.1:12345".parse().unwrap();
        let ip = "1.1.1.1".parse().unwrap();
        let profile = "proxies:\n  - {name: Other, type: socks5, server: other.invalid, port: 3128}\n  - {name: Test, type: socks5, server: localhost, port: 1080}\n";
        let config = gen_mihomo::diagnosis_clash(profile, "Test", proxy, USER, "fixture", ip).unwrap();
        let doc: serde_json::Value = serde_yaml_ng::from_str(&config).unwrap();
        assert_eq!(doc["proxies"].as_array().unwrap().len(), 1);
        assert_eq!(doc["proxies"][0]["server"], "localhost");
        assert_eq!(doc["allow-lan"], false);
        assert_eq!(doc["authentication"], json!(["kova:fixture"]));
        assert_eq!(doc["rules"], json!([
            "AND,((NETWORK,TCP),(SRC-IP-CIDR,127.0.0.1/32),(IP-CIDR,1.1.1.1/32,no-resolve),(DST-PORT,443)),udp-test-server",
            "MATCH,REJECT"
        ]));
        assert!(gen_mihomo::diagnosis_clash(profile, "Missing", proxy, USER, "fixture", ip).is_none());
        let node = kova_core::links::parse_link("trojan://pw@localhost:443#Test").unwrap();
        let config = gen_xray::diagnosis_config(&node, proxy, USER, "fixture", ip, &RuntimeOptions::default()).unwrap();
        let doc: serde_json::Value = serde_json::from_str(&config).unwrap();
        assert_eq!(doc["inbounds"][0]["listen"], "127.0.0.1");
        assert_eq!(doc["inbounds"][0]["settings"]["auth"], "password");
        assert_eq!(doc["inbounds"][0]["settings"]["udp"], false);
        assert_eq!(doc["outbounds"].as_array().unwrap().len(), 2);
        assert_eq!(doc["outbounds"][0]["protocol"], "blackhole");
        assert_eq!(doc["outbounds"][1]["protocol"], "trojan");
        assert_eq!(doc["routing"]["rules"], json!([{
            "inboundTag": ["udp-test"], "network": "tcp", "ip": ["1.1.1.1"], "port": "443",
            "sourceIP": ["127.0.0.1"], "outboundTag": "udp-test-server"
        }]));
    }

    // A one-shot SOCKS server that never connects to the requested address.
    // The pinned loopback IP differs from the proxy and from localhost.
    async fn tls_refusal(mut stream: TcpStream) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        assert_eq!(stream.read_u8().await.unwrap(), 5);
        let mut methods = vec![0; stream.read_u8().await.unwrap() as usize];
        stream.read_exact(&mut methods).await.unwrap();
        assert!(methods.contains(&2));
        stream.write_all(&[5, 2]).await.unwrap();
        let mut auth = [0; 14];
        stream.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x04kova\x07fixture");
        stream.write_all(&[1, 0]).await.unwrap();

        let mut connect = [0; 10];
        stream.read_exact(&mut connect).await.unwrap();
        assert_eq!(connect, [5, 1, 0, 1, 127, 0, 0, 2, 1, 187]);
        stream.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 1]).await.unwrap();
        let mut record = [0; 5];
        stream.read_exact(&mut record).await.unwrap();
        assert_eq!(record[0], 22);
        let mut hello = vec![0; u16::from_be_bytes([record[3], record[4]]) as usize];
        stream.read_exact(&mut hello).await.unwrap();
        assert!(hello.windows(node_diagnosis::HOST.len()).any(|s| s == node_diagnosis::HOST.as_bytes()));
        // TLS fatal handshake_failure.
        stream.write_all(&[21, 3, 3, 0, 2, 2, 40]).await.unwrap();
    }

    #[tokio::test]
    async fn diagnosis_socks_connect_uses_the_pinned_ip_and_tls_uses_the_hostname() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let SocketAddr::V4(proxy) = listener.local_addr().unwrap() else { unreachable!() };
        let tcp = TcpStream::connect(proxy).await.unwrap();
        // Accept and close the listener before starting the probe. A reconnect cannot work.
        let (stream, _) = listener.accept().await.unwrap();
        drop(listener);
        let request = node_diagnosis::download(tcp, proxy, "fixture", "127.0.0.2".parse().unwrap());
        let (result, ()) = timeout(START_LIMIT, async { tokio::join!(request, tls_refusal(stream)) }).await.unwrap();
        assert_eq!(result, NodeDiagnosis::empty(DiagnosisStatus::Handshake));
    }

    #[tokio::test]
    #[ignore = "uses the pinned Mihomo and Xray executables in target/test-cores"]
    async fn diagnosis_uses_the_selected_loopback_server_and_reaps_both_cores() {
        let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-cores").canonicalize().unwrap();
        let runtime = tempfile::tempdir_in(cache.parent().unwrap()).unwrap();
        let upstream = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let port = upstream.local_addr().unwrap().port();
        let target = "127.0.0.2".parse().unwrap();
        for core in [CoreKind::Mihomo, CoreKind::Xray] {
            let node = Node {
                name: "Selected".into(), server: "127.0.0.1".into(), port,
                protocol: Protocol::Socks { username: Some(USER.into()), password: Some("fixture".into()) },
                transport: kova_core::model::Transport::Tcp, tls: None, udp: false, mux: None,
            };
            let server = Server::Generated { node: Box::new(node), core, approved_authorities: false };
            let bin = cores::binary_path(&cache, core);
            let (_stop, shared) = watch::channel(Interruption::Stopped);
            let (_vpn, activation) = watch::channel(());
            let interruption = TcpInterruption { shared, activation };
            let (_caller, cancelled) = oneshot::channel();
            let probe = run_diagnosis(&server, &bin, runtime.path(), target, interruption, cancelled);
            let refusal = async { tls_refusal(upstream.accept().await.unwrap().0).await };
            let (result, ()) = timeout(Duration::from_secs(12), async { tokio::join!(probe, refusal) }).await.unwrap();
            assert_eq!(result.unwrap(), NodeDiagnosis::empty(DiagnosisStatus::Handshake), "{core:?}");
            assert!(std::fs::read_dir(runtime.path()).unwrap().next().is_none());
        }
    }

    #[tokio::test]
    async fn diagnosis_waits_for_late_dial_evidence_without_exposing_log_lines() {
        let proxy = "127.0.0.1:12345".parse().unwrap();
        let (tx, evidence) = mpsc::channel(1);
        let (_, sink) = ready_signal(CoreKind::Mihomo, proxy, Some(tx));
        let failed = NodeDiagnosis::empty(DiagnosisStatus::Failed);
        let late = async {
            sleep(Duration::from_millis(15)).await;
            sink("mihomo", "[TCP] dial udp-test-server (match AND/) 127.0.0.1:1 --> 127.0.0.2:443 error: lookup private.invalid: no such host");
            sink("mihomo", "unrelated error");
        };
        let (result, ()) = tokio::join!(explain_empty(failed, evidence), late);
        assert_eq!(result, NodeDiagnosis::empty(DiagnosisStatus::Dns));
        let (_tx, evidence) = mpsc::channel(1);
        assert_eq!(explain_empty(failed, evidence).await, failed);
    }

    #[tokio::test]
    #[ignore = "uses the pinned Mihomo executable in target/test-cores"]
    async fn diagnosis_reports_a_refused_loopback_upstream() {
        let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-cores").canonicalize().unwrap();
        let runtime = tempfile::tempdir_in(cache.parent().unwrap()).unwrap();
        // Reserve a port without listening. Only this fixture owns the address.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let port = socket.local_addr().unwrap().port();
        let server = Server::Clash {
            name: "Test".into(),
            profile: format!("proxies: [{{name: Test, type: socks5, server: 127.0.0.1, port: {port}}}]").into(),
        };
        let bin = cores::binary_path(&cache, server.core());
        let (_stop, shared) = watch::channel(Interruption::Stopped);
        let (_vpn, activation) = watch::channel(());
        let interruption = TcpInterruption { shared, activation };
        let (_caller, cancelled) = oneshot::channel();
        let result = run_diagnosis(&server, &bin, runtime.path(), "127.0.0.2".parse().unwrap(), interruption, cancelled).await.unwrap();
        assert_eq!(result, NodeDiagnosis::empty(DiagnosisStatus::Refused));
        assert!(std::fs::read_dir(runtime.path()).unwrap().next().is_none());
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn vpn_activation_cancels_pending_diagnosis_without_interrupting_udp() {
        let data = tempfile::tempdir().unwrap();
        let engine = Engine::new(data.path()).unwrap();
        let profile = engine.add_profile("trojan://pw@127.0.0.1:443#Saved", None).await.unwrap();
        // Reach DNS without installing or starting a helper.
        let bin = cores::binary_path(&engine.paths.cores_dir(), CoreKind::Mihomo);
        std::fs::write(bin, []).unwrap();
        let mut resolving = false;
        let check = engine.diagnose_node_on(&profile.id, "Saved", async {
            resolving = true;
            engine.set_tun_fd(Some(-1));
            assert_eq!(engine.take_tun_fd(), Some(-1));
            std::future::pending().await
        });
        let result = timeout(Duration::from_secs(1), check).await.unwrap();
        assert!(resolving);
        assert_eq!(result, NodeDiagnosis::empty(DiagnosisStatus::Unavailable));

        let Ok((lock, udp)) = engine.begin_probe() else { panic!("diagnosis still holds the probe lock") };
        engine.set_tun_fd(Some(-1));
        assert!(!udp.has_changed().unwrap());
        drop(lock);
        assert!(engine.begin_tcp_probe().is_none());
        assert_eq!(engine.take_tun_fd(), Some(-1));
        assert!(engine.begin_tcp_probe().is_some());
    }

    #[test]
    fn xray_udp_opt_out_still_allows_tcp_checks() {
        let mut node = kova_core::links::parse_link("trojan://pw@127.0.0.1:443#Saved").unwrap();
        node.udp = false;
        let server = Server::generated(node.clone(), CorePreference::Xray, false).unwrap();
        assert!(server.can_probe(false));
        assert!(!server.can_probe(true));
        node.tls.as_mut().unwrap().insecure = true;
        assert!(Server::generated(node, CorePreference::Xray, false).is_none());
    }

    #[tokio::test]
    async fn diagnosis_shares_udp_exclusion_and_hides_profile_errors() {
        let data = tempfile::tempdir().unwrap();
        let engine = Engine::new(data.path()).unwrap();
        let unavailable = NodeDiagnosis::empty(DiagnosisStatus::Unavailable);
        let lock = engine.udp_test.lock().await;
        assert!(matches!(engine.begin_probe(), Err(Interruption::Busy)));
        assert_eq!(engine.diagnose_node("missing", "private").await, unavailable);
        drop(lock);
        assert_eq!(engine.diagnose_node("missing", "private").await, unavailable);
        engine.holding.store(true, Ordering::Release);
        assert!(matches!(engine.begin_probe(), Err(Interruption::KillSwitch)));
        assert_eq!(engine.diagnose_node("missing", "private").await, unavailable);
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
        let (ready, sink) = ready_signal(CoreKind::Xray, upstream, None);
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
            let (mut helper, ready, _scratch) = start_test_core(core, &bin, &engine.paths.runtime_dir(), proxy, &config, None).unwrap();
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
            let (mut helper, ready, _scratch) = start_test_core(core, &bin, &engine.paths.runtime_dir(), occupied, &config, None).unwrap();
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

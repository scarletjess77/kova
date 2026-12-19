//! End-to-end: real Mihomo and Xray binaries, a local Xray server, real traffic.
//!
//! Downloads both cores from GitHub on first run (cached in `target/test-cores`): the
//! versions pinned in `scripts/android-cores.json`, which every Kova build ships.
//! Run with: `cargo test -p kova-engine --test e2e -- --ignored --nocapture`

use std::path::PathBuf;
use std::time::Duration;

use kova_core::CoreKind;
use kova_core::lookup::Owner;
use kova_core::options::{Mode, PROXY, Preset, Rule, RuleKind, TorrentRoute};
use kova_engine::{Engine, RouteAnswer, RuleHits, Way, cores};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

fn cache_dir() -> PathBuf {
    let d = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-cores");
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A port free for TCP and for UDP: Mihomo's proxy port and a Hysteria2 server need
/// UDP, and the system hands out TCP ports whose UDP side is taken or reserved.
fn free_port() -> u16 {
    // Held until one is found, so the system goes on to other ports.
    let mut refused = Vec::new();
    loop {
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = tcp.local_addr().unwrap().port();
        if std::net::UdpSocket::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
        refused.push(tcp);
        assert!(refused.len() < 500, "no port is free for both TCP and UDP");
    }
}

/// Whether nothing holds `port` of `addr`, for TCP or for UDP.
fn free_on(addr: &str, port: u16) -> bool {
    std::net::TcpListener::bind((addr, port)).is_ok() && std::net::UdpSocket::bind((addr, port)).is_ok()
}

/// A free port whose next one is free too: Xray in front also listens on the port above
/// the proxy port. Taken from below the range the system hands out for outgoing
/// connections (49152+ on Windows, 32768+ on Linux), where the other tests' connections
/// could take the second port before Xray does.
fn free_port_pair() -> u16 {
    let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos() as u16;
    (0..6000u16)
        .map(|i| 20000 + (seed.wrapping_add(i * 2)) % 12000)
        .find(|&p| free_on("127.0.0.1", p) && free_on("127.0.0.1", p + 1))
        .expect("two free ports in a row")
}

async fn ensure_cores() -> PathBuf {
    // The tests run in parallel and share the cache: one download at a time.
    static ONE_AT_A_TIME: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _one = ONE_AT_A_TIME.lock().await;
    let dir = cache_dir();
    // The versions Kova's builds ship, so the tests check what users get.
    for core in [CoreKind::Mihomo, CoreKind::Xray] {
        let pinned = cores::pinned_tag(core);
        let installed = cores::installed_version(&dir, core);
        if installed.as_deref().map(|v| v.trim_start_matches('v')) != Some(pinned.trim_start_matches('v')) {
            let tag = cores::install_pinned(&dir, core).await.expect("install core");
            eprintln!("installed {} {tag}", core.label());
        }
    }
    dir
}

/// Wait until the test server `server` accepts connections on every one of `ports`.
async fn listening(server: &mut tokio::process::Child, ports: &[u16]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    for &port in ports {
        // Bounded: Windows takes seconds to give up on a port nothing listens on.
        while !matches!(tokio::time::timeout(Duration::from_millis(500), tokio::net::TcpStream::connect(("127.0.0.1", port))).await, Ok(Ok(_))) {
            assert!(server.try_wait().unwrap().is_none(), "test server exited");
            assert!(tokio::time::Instant::now() < deadline, "the test server does not listen on port {port}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }
    assert!(server.try_wait().unwrap().is_none(), "test server exited");
}

/// Wait until the test Mihomo `server` says its listener `name` is up (it serves UDP
/// only, which can't be tried by connecting), and show what it logs from then on.
async fn mihomo_listening(server: &mut tokio::process::Child, name: &str) {
    use tokio::io::{AsyncBufReadExt, BufReader};
    let mut lines = BufReader::new(server.stdout.take().expect("the server's output is piped")).lines();
    let up = format!("[{name}] proxy listening at");
    let wait = async {
        let mut seen = Vec::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            let done = line.contains(&up);
            assert!(!line.contains("listen err"), "{line}");
            seen.push(line);
            if done {
                return;
            }
        }
        panic!("the test server ended before it listened:\n{}", seen.join("\n"));
    };
    tokio::time::timeout(Duration::from_secs(30), wait).await.expect("the test server did not say it listens");
    tokio::spawn(async move {
        while let Ok(Some(line)) = lines.next_line().await {
            eprintln!("test server: {line}");
        }
    });
}

/// The length of the TLS handshake record that `bytes` begin with, from its header.
fn first_record(bytes: &[u8]) -> Option<usize> {
    match bytes {
        [0x16, 3, _, high, low, ..] => Some(usize::from(u16::from_be_bytes([*high, *low]))),
        _ => None,
    }
}

/// A TCP relay in front of `port` that records what the first reads of each connection
/// bring, to see how a client's first bytes (a TLS greeting) are cut up.
async fn recording_relay(port: u16) -> (u16, std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let relay = l.local_addr().unwrap().port();
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let log = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut inbound, _)) = l.accept().await else { return };
            let log = log.clone();
            tokio::spawn(async move {
                let Ok(mut outbound) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return };
                // The first few reads, one by one, before relaying the rest both ways.
                let mut first = Vec::new();
                let mut buf = vec![0u8; 16384];
                for _ in 0..4 {
                    match tokio::time::timeout(Duration::from_millis(300), inbound.read(&mut buf)).await {
                        Ok(Ok(n)) if n > 0 => {
                            first.extend_from_slice(&buf[..n]);
                            if outbound.write_all(&buf[..n]).await.is_err() {
                                return;
                            }
                        }
                        _ => break,
                    }
                }
                log.lock().unwrap().push(first);
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
            });
        }
    });
    (relay, seen)
}

/// A tiny HTTP server that answers every request with `hello from target`.
async fn target_server() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = "hello from target";
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn connects_through_ws_and_bridged_xhttp() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let status = engine.core_status(false).await;
    eprintln!("cores: {status:?}");
    assert!(status.iter().all(|s| s.installed.is_some()));

    // Local Xray acting as the remote server. From Xray 26 a server refuses private and
    // loopback targets unless `finalRules` allows them; every test server here does, as
    // the test targets run on this machine.
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let (ws_port, xh_port) = (free_port(), free_port());
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "inbounds": [
                { "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                  "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } },
                { "listen": "127.0.0.1", "port": xh_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                  "streamSettings": { "network": "xhttp", "xhttpSettings": { "path": "/x" } } }
            ],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray))
        .args(["run", "-c", server_cfg.to_str().unwrap()])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    listening(&mut server, &[ws_port, xh_port]).await;

    let target = target_server().await;

    // Settings: never touch the real system proxy in tests; send `localhost` through the proxy.
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.controller_port = free_port();
    s.core.presets.clear();
    s.core.custom_rules = vec![Rule::new(RuleKind::Domain, "localhost", PROXY)];
    engine.update_settings(s.clone()).await.unwrap();

    let links = format!(
        "vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Local WS\n\
         vless://{uuid}@127.0.0.1:{xh_port}?encryption=none&security=none&type=xhttp&path=%2Fx&mode=packet-up#Local XHTTP\n"
    );
    let profile = engine.add_profile(&links, Some("E2E".into())).await.unwrap();
    assert_eq!(profile.node_count, 2);

    // Latency test while disconnected spins up a temporary tester.
    let delays = engine.test_delays(None).await.unwrap();
    eprintln!("offline delays: {delays:?}");
    assert!(delays.get("Local WS").copied().flatten().is_some(), "WS node should answer");
    assert!(delays.get("Local XHTTP").copied().flatten().is_some(), "bridged XHTTP node should answer");

    // A busy proxy port is reported up front instead of starting a core without a listener.
    {
        let _squatter = std::net::TcpListener::bind(("127.0.0.1", s.core.mixed_port)).unwrap();
        let err = engine.start().await.expect_err("start must fail while the port is taken");
        assert!(err.to_string().contains("already used"), "unexpected error: {err}");
        assert!(!engine.status().running);
    }
    // Taken for UDP alone too: Mihomo would run on with nothing listening on the port.
    {
        let _squatter = std::net::UdpSocket::bind(("127.0.0.1", s.core.mixed_port)).unwrap();
        let err = engine.start().await.expect_err("start must fail while the port's UDP side is taken");
        assert!(err.to_string().contains("already used"), "unexpected error: {err}");
        assert!(!engine.status().running);
    }

    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
    let st = engine.status();
    eprintln!("status: {st:?}");
    assert!(st.running);
    assert_eq!(st.core, Some(CoreKind::Mihomo));
    assert!(st.sidecar, "XHTTP node should be bridged through Xray");
    assert_eq!(st.bridged, vec!["Local XHTTP".to_string()]);

    let client = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", s.core.mixed_port)).unwrap()).timeout(Duration::from_secs(10)).build().unwrap();
    for node in ["Local WS", "Local XHTTP"] {
        engine.select(PROXY, node).await.unwrap();
        let body = client.get(format!("http://localhost:{target}/")).send().await.unwrap_or_else(|e| panic!("request via {node} failed: {e}")).text().await.unwrap();
        assert_eq!(body, "hello from target", "via {node}");
        eprintln!("ok via {node}");
    }

    let snap = engine.proxies().await.unwrap();
    let proxy_group = snap.groups.iter().find(|g| g.name == PROXY).unwrap();
    assert_eq!(proxy_group.now, "Local XHTTP");
    // Global mode must go through the main group, not Mihomo's default DIRECT.
    let global = snap.groups.iter().find(|g| g.name == "GLOBAL").unwrap();
    assert_eq!(global.now, PROXY);

    // A settings save from the UI carries an old copy of the selections; it must not win.
    let mut stale = s.clone();
    stale.selections.clear();
    stale.core.mode = kova_core::options::Mode::Global;
    engine.update_settings(stale).await.unwrap();
    assert!(!engine.settings().selections.is_empty(), "selections were overwritten by a stale save");

    // If the core dies on its own, the engine notices and reports it (hybrid mode included).
    // Only the Mihomo this test started is stopped: the machine may be running Kova for real.
    #[cfg(windows)]
    {
        // Started by this test process and running from this test's data folder: the
        // other tests here run in the same process.
        let dir = root.path().file_name().unwrap().to_string_lossy().to_string();
        let filter = format!("Name='mihomo.exe' AND ParentProcessId={} AND CommandLine LIKE '%{dir}%'", std::process::id());
        let script = format!("Get-CimInstance Win32_Process -Filter \"{filter}\" | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}");
        let _ = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output();
        let mut noticed = false;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let st = engine.status();
            if !st.running && st.error.is_some() {
                noticed = true;
                break;
            }
        }
        assert!(noticed, "a crashed core was not reported: {:?}", engine.status());
    }

    engine.stop().await.unwrap();
    assert!(!engine.status().running);
    let _ = server.kill().await;
}

/// Like [`target_server`], but answers after a pause, so the connection can be looked
/// up in Mihomo while it is open.
async fn slow_server() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                tokio::time::sleep(Duration::from_millis(1500)).await;
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nslow").await;
            });
        }
    });
    port
}

/// The running Mihomo's controller, read from the config the engine wrote.
struct Controller {
    base: String,
    secret: String,
    config: serde_yaml_ng::Value,
}

impl Controller {
    fn read(root: &std::path::Path) -> Self {
        let text = std::fs::read_to_string(root.join("runtime/main/mihomo/config.yaml")).unwrap();
        let config: serde_yaml_ng::Value = serde_yaml_ng::from_str(&text).unwrap();
        let base = format!("http://{}", config["external-controller"].as_str().unwrap());
        Self { base, secret: config["secret"].as_str().unwrap().to_string(), config }
    }

    async fn get(&self, path: &str) -> serde_json::Value {
        let c = reqwest::Client::builder().no_proxy().build().unwrap();
        c.get(format!("{}{path}", self.base)).bearer_auth(&self.secret).send().await.unwrap().json().await.unwrap()
    }

    fn listener_port(&self, name: &str) -> u16 {
        let l = self.config["listeners"].as_sequence().unwrap().iter().find(|l| l["name"].as_str() == Some(name)).unwrap();
        l["port"].as_u64().unwrap() as u16
    }

    async fn rule_count(&self, provider: &str) -> u64 {
        self.get("/providers/rules").await["providers"][provider]["ruleCount"].as_u64().unwrap_or(0)
    }

    /// Fetch `url` through local port `via` and report the rule and chain Mihomo used.
    /// Fetch `url` through the local port `via` (with Kova's login when `password` isn't
    /// empty) and see which rule and chain Mihomo used.
    async fn route_of(&self, url: &str, via: u16, password: &str) -> (String, Vec<String>) {
        let proxy = if password.is_empty() { format!("http://127.0.0.1:{via}") } else { format!("http://kova:{password}@127.0.0.1:{via}") };
        let client = reqwest::Client::builder().proxy(reqwest::Proxy::all(proxy).unwrap()).build().unwrap();
        let req = tokio::spawn({
            let url = url.to_string();
            async move { client.get(url).send().await.unwrap().text().await.unwrap() }
        });
        // Wait for the connection to show up: with the other tests' cores running at the
        // same time it can take a while.
        let port = url.trim_end_matches('/').rsplit(':').next().unwrap().to_string();
        let mut open = None;
        for _ in 0..20 {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let conns = self.get("/connections").await;
            open = conns["connections"].as_array().unwrap().iter().find(|c| c["metadata"]["destinationPort"].as_str() == Some(port.as_str())).cloned();
            if open.is_some() {
                break;
            }
        }
        let c = open.expect("connection is open");
        assert_eq!(req.await.unwrap(), "slow");
        let chains = c["chains"].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
        (c["rule"].as_str().unwrap_or_default().to_string(), chains)
    }
}

/// Smart routing against the real Mihomo: the config with learned lists and probe
/// ports is accepted, learned sites apply and go away without a restart, the probe
/// ports skip the rules, and a proxy that is down teaches nothing.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn smart_routing_in_real_mihomo() {
    use kova_core::smart::{PROVIDER_PROXY, PROVIDER_PROXY_IP, parse_dial_failure, parse_opened};
    use kova_engine::smart::reaches;

    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    // A site learned in an earlier session.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let learned = serde_json::json!([{ "domain": "localhost", "route": "proxy", "reason": "reset", "learned_at": now }]);
    std::fs::write(root.path().join("learned.json"), learned.to_string()).unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }

    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let ws_port = free_port();
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                           "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray)).args(["run", "-c", server_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
    listening(&mut server, &[ws_port]).await;
    let slow = slow_server().await;

    // Never touch the real system proxy; nothing in this test enables TUN.
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    s.core.custom_rules.clear();
    s.core.smart_routing = true;
    engine.update_settings(s.clone()).await.unwrap();
    let dead = free_port();
    let links = format!(
        "vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Local WS\n\
         vless://{uuid}@127.0.0.1:{dead}?encryption=none&security=none&type=ws&path=%2Fws#Dead\n"
    );
    engine.add_profile(&links, Some("Smart".into())).await.unwrap();
    let mut events = engine.subscribe();
    engine.start().await.unwrap_or_else(|e| panic!("Mihomo rejected the smart-routing config: {e}"));
    engine.select(PROXY, "Local WS").await.unwrap();
    let ctl = Controller::read(root.path());
    let url = format!("http://localhost:{slow}/");

    // The learned list reached Mihomo (one line is a placeholder) and routes the site
    // through the proxy, where without it `localhost` would go direct.
    let mut count = 0;
    for _ in 0..20 {
        count = ctl.rule_count(PROVIDER_PROXY).await;
        if count == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert_eq!(count, 2, "learned list not loaded");
    let (rule, chains) = ctl.route_of(&url, s.core.mixed_port, "").await;
    assert_eq!(rule, "RuleSet");
    assert!(chains.contains(&"Local WS".to_string()), "{chains:?}");

    // Forgetting it applies at once, without restarting the core.
    let since = engine.status().since;
    engine.forget_learned("localhost").await.unwrap();
    assert_eq!(ctl.rule_count(PROVIDER_PROXY).await, 1);
    let (rule, chains) = ctl.route_of(&url, s.core.mixed_port, "").await;
    assert_ne!(rule, "RuleSet");
    assert_eq!(chains, ["DIRECT"]);
    assert_eq!(engine.status().since, since, "the core was restarted");

    // Every opened connection is logged with the rule that chose its route; spotting
    // resets right after the greeting depends on reading these lines.
    let mut opened = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while opened.is_none() && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(kova_engine::Event::Log { source, message, .. })) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await
            && source == "mihomo" {
                opened = message.find("[TCP] ").and_then(|i| parse_opened(&message[i..])).filter(|o| o.host == "localhost" && o.direct);
            }
    }
    let o = opened.expect("Mihomo's line for an opened connection was not recognised");
    assert_eq!(o.port, slow);
    assert_ne!(o.rule, "RuleSet(kova-learned-proxy)", "the forgotten site still matched the learned list");

    // The probe ports ignore the rules: one always uses the proxy, one always goes direct.
    // Only Kova may use them.
    let password = engine.settings().core.local_password;
    assert!(!password.is_empty());
    let (_, chains) = ctl.route_of(&url, ctl.listener_port("kova-probe-proxy"), &password).await;
    assert!(chains.contains(&"Local WS".to_string()), "{chains:?}");
    let (_, chains) = ctl.route_of(&url, ctl.listener_port("kova-probe-direct"), &password).await;
    assert_eq!(chains, ["DIRECT"]);
    let anyone = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", ctl.listener_port("kova-probe-direct"))).unwrap()).build().unwrap();
    assert_eq!(anyone.get(&url).send().await.unwrap().status(), 407, "a probe port let in a program without the login");

    // Bare addresses (apps that connect without a name, as in TUN mode) are checked at
    // the connection level through the same ports. Their list is loaded too.
    assert_eq!(ctl.rule_count(PROVIDER_PROXY_IP).await, 1);
    let open: std::net::SocketAddr = format!("127.0.0.1:{slow}").parse().unwrap();
    let closed: std::net::SocketAddr = format!("127.0.0.1:{}", free_port()).parse().unwrap();
    for name in ["kova-probe-direct", "kova-probe-proxy"] {
        let port = ctl.listener_port(name);
        assert!(reaches(port, &password, open).await, "{name}: an open port looked closed");
        // Through VLESS the server reports a failed connection only after accepting it.
        assert!(!reaches(port, &password, closed).await, "{name}: a closed port looked open");
    }

    // With the proxy down every site fails through it. That must teach nothing, or every
    // site would end up "refusing the proxy". The warning Mihomo prints for the failure
    // is the one the learner reads.
    engine.select(PROXY, "Dead").await.unwrap();
    let client = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", s.core.mixed_port)).unwrap()).timeout(Duration::from_secs(5)).build().unwrap();
    let _ = client.get("http://example.com/").send().await;
    let mut parsed = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while parsed.is_none() && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(kova_engine::Event::Log { source, message, .. })) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await
            && source == "mihomo" {
                parsed = message.find("[TCP] dial").and_then(|i| parse_dial_failure(&message[i..]));
            }
    }
    let f = parsed.expect("Mihomo's dial warning was not recognised");
    assert!(f.rule == "Match" && !f.direct && f.host == "example.com", "{f:?}");
    tokio::time::sleep(Duration::from_secs(8)).await;
    assert!(engine.learned_sites().is_empty(), "learned from a dead proxy: {:?}", engine.learned_sites());

    engine.stop().await.unwrap();
    let _ = server.kill().await;
}

/// Smart routing tells Kova's rules from a subscription's by the name Mihomo logs them
/// under: every rule Kova puts into the config must be known by the name the real core
/// gives it, however it is written.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn smart_routing_knows_its_rules_as_real_mihomo_names_them() {
    use kova_core::smart::{Action, Origin, parse_opened, rule_key};

    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let slow = slow_server().await;

    // Never touch the real system proxy; nothing in this test enables TUN.
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.smart_routing = true;
    s.core.presets = vec![Preset::DirectRu, Preset::BlockAds, Preset::DirectCn, Preset::DirectIr];
    s.core.torrent = Some(TorrentRoute::Direct);
    let rule = |kind, value: &str| Rule::new(kind, value, "DIRECT");
    s.core.custom_rules = vec![
        rule(RuleKind::Domain, "Upper.Example.ORG"),
        rule(RuleKind::Domain, "\u{130}stanbul.example"),
        rule(RuleKind::DomainSuffix, " РФ "),
        rule(RuleKind::DomainKeyword, "ΟΔΟΣ"),
        rule(RuleKind::Geosite, "CATEGORY-ADS-ALL"),
        rule(RuleKind::Geoip, "PRIVATE"),
        rule(RuleKind::IpCidr, "10.1.2.3/8"),
        rule(RuleKind::IpCidr, "2001:0DB8:0:0::1/32"),
        rule(RuleKind::IpCidr, "::FFFF:102:304/120"),
        rule(RuleKind::IpCidr, "::1.2.3.4/128"),
        rule(RuleKind::ProcessName, " My App.EXE "),
    ];
    engine.update_settings(s.clone()).await.unwrap();
    engine.add_profile(&format!("vless://b831381d-6324-4d53-ad4f-8cda48b30811@127.0.0.1:{}?encryption=none&security=none#Unused\n", free_port()), Some("Names".into())).await.unwrap();
    let mut events = engine.subscribe();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));

    let scope = kova_core::gen_mihomo::smart_scope(&engine.settings().core, false);
    let listed: Vec<String> = engine.mihomo().await.unwrap().rules().await.unwrap().iter().map(|r| rule_key(&r.kind, &r.payload)).collect();
    // The profile is made of links, so every rule is Kova's: none may pass for a
    // subscription's.
    for name in &listed {
        assert_ne!(scope.action(name), Some(Action::Suggest(Origin::Profile)), "{name} is not known as Kova's");
    }
    for r in &s.core.custom_rules {
        assert!(listed.contains(&r.log_key()), "Mihomo names {r:?} otherwise than {}: {listed:?}", r.log_key());
    }
    for name in ["GeoIP(ru)", "GeoIP(cn)", "GeoIP(ir)"] {
        assert!(listed.iter().any(|l| l == name) && scope.action(name) == Some(Action::Suggest(Origin::Preset)), "{name}: {listed:?}");
    }

    // And in the line it logs for a connection.
    let client = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", s.core.mixed_port)).unwrap()).timeout(Duration::from_secs(10)).build().unwrap();
    assert_eq!(client.get(format!("http://127.0.0.1:{slow}/")).send().await.unwrap().text().await.unwrap(), "slow");
    let mut opened = None;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while opened.is_none() && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(kova_engine::Event::Log { source, message, .. })) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await
            && source == "mihomo" {
                opened = message.find("[TCP] ").and_then(|i| parse_opened(&message[i..])).filter(|o| o.port == slow);
            }
    }
    let o = opened.expect("Mihomo logged no line for the connection");
    assert_eq!(o.rule, "GeoIP(private)");
    assert_eq!(scope.action(&o.rule), Some(Action::Suggest(Origin::User)));

    engine.stop().await.unwrap();
}

/// A chosen node that stops answering is swapped for one that works, after two failed
/// checks in a row, and the chosen node stays when it answers.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn switches_away_from_a_dead_node() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let ws_port = free_port();
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                           "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray))
        .args(["run", "-c", server_cfg.to_str().unwrap()])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    listening(&mut server, &[ws_port]).await;

    let target = target_server().await;
    let target_url = format!("http://127.0.0.1:{target}/");
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.controller_port = free_port();
    s.core.presets.clear();
    s.core.mode = Mode::Global;
    s.core.test_url = target_url.clone();
    engine.update_settings(s).await.unwrap();

    // Keep the dead node's port reserved and close every connection without a WebSocket handshake.
    let dead_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead = dead_listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((stream, _)) = dead_listener.accept().await {
            drop(stream);
        }
    });
    let live_link = format!("vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws");
    let links = format!(
        "{live_link}#Live\n{live_link}#Backup\n\
         vless://{uuid}@127.0.0.1:{dead}?encryption=none&security=none&type=ws&path=%2Fws#Dead\n"
    );
    engine.add_profile(&links, Some("Switch".into())).await.unwrap();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));

    let client = reqwest::Client::builder()
        .proxy(reqwest::Proxy::all(engine.proxy_url().unwrap()).unwrap())
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();
    let get_target = || async { client.get(&target_url).send().await?.error_for_status()?.text().await };

    engine.select(PROXY, "Live").await.unwrap();
    assert_eq!(get_target().await.unwrap(), "hello from target");
    let api = engine.mihomo().await.unwrap();
    assert!(api.delay("Backup", &target_url, 5000).await.unwrap().is_some(), "backup node should answer");
    for _ in 0..2 {
        assert_eq!(engine.check_node().await, None, "a working node was replaced");
        assert_eq!(engine.current_node().await.as_deref(), Some("Live"));
    }

    engine.select(PROXY, "Dead").await.unwrap();
    assert!(get_target().await.is_err(), "traffic went through the dead node");
    assert_eq!(engine.check_node().await, None, "one failed check is not enough");
    assert_eq!(engine.current_node().await.as_deref(), Some("Dead"));
    let (previous, next) = engine.check_node().await.expect("second failed check should switch nodes");
    assert_eq!(previous, "Dead");
    assert!(matches!(next.as_str(), "Live" | "Backup"), "switched to {next}");
    assert_eq!(engine.current_node().await.as_deref(), Some(next.as_str()));
    assert_eq!(get_target().await.unwrap(), "hello from target");

    // For this connection only: the user's own choice stays saved on disk.
    let saved: kova_engine::store::Settings = serde_json::from_slice(&std::fs::read(engine.paths.settings()).unwrap()).unwrap();
    let key = format!("{}/{PROXY}", saved.active_profile.unwrap());
    assert_eq!(saved.selections.get(&key).map(String::as_str), Some("Dead"));

    let mut s = engine.settings();
    s.auto_switch = false;
    engine.update_settings(s).await.unwrap();
    engine.select(PROXY, "Dead").await.unwrap();
    for _ in 0..3 {
        assert_eq!(engine.check_node().await, None, "switched with the option off");
    }
    assert_eq!(engine.current_node().await.as_deref(), Some("Dead"));

    engine.stop().await.unwrap();
    let _ = server.kill().await;
}

#[tokio::test]
#[ignore = "diagnose probes public internet endpoints"]
async fn diagnostics_skip_connection_checks_without_setup() {
    use kova_engine::diag::State;

    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    let steps = engine.diagnose().await;
    // These checks have the same outcome whether or not the public internet probe answers.
    for (id, expected_state, expected_fix) in [
        ("profile", State::Fail, Some("add-profile")),
        ("cores", State::Fail, Some("install-cores")),
        ("running", State::Skipped, None),
        ("node", State::Skipped, None),
        ("dns", State::Skipped, None),
        ("through", State::Skipped, None),
        ("capture", State::Skipped, None),
    ] {
        let step = steps.iter().find(|step| step.id == id).unwrap_or_else(|| panic!("no {id} step"));
        assert_eq!((step.state, step.fix), (expected_state, expected_fix), "{id}: {steps:?}");
    }
}

/// A first start where the routing data can't be downloaded directly (GitHub blocked):
/// Kova connects without it, fetches it through the server, and reconnects with every
/// rule. Here the data lives at a name only the server can resolve.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn first_start_gets_routing_data_through_the_server() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        let is_data = e.path().extension().is_some_and(|x| x == "dat");
        if e.path().is_file() && !is_data {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    assert!(!engine.paths.cores_dir().join("geosite.dat").exists());

    // The routing data, served locally.
    let files = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let files_port = files.local_addr().unwrap().port();
    let cache = cores_cache.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = files.accept().await else { return };
            let cache = cache.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let head = String::from_utf8_lossy(&buf[..n]).to_string();
                let body = if head.contains("GET /sub ") {
                    b"vless://b831381d-6324-4d53-ad4f-8cda48b30811@203.0.113.1:443?security=tls#Sub".to_vec()
                } else {
                    std::fs::read(cache.join(if head.contains("geoip.dat") { "geoip.dat" } else { "geosite.dat" })).unwrap()
                };
                let crlf = "\r\n";
                let _ = s.write_all(format!("HTTP/1.1 200 OK{crlf}Content-Length: {}{crlf}Connection: close{crlf}{crlf}", body.len()).as_bytes()).await;
                let _ = s.write_all(&body).await;
            });
        }
    });

    // The server resolves "geodata.test" for its own outbound; nothing else can.
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let ws_port = free_port();
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "dns": { "hosts": { "geodata.test": "127.0.0.1", "subs.kova-e2e": "127.0.0.1" } },
            "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                           "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "domainStrategy": "UseIP", "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray))
        .args(["run", "-c", server_cfg.to_str().unwrap()])
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    listening(&mut server, &[ws_port]).await;

    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.controller_port = free_port();
    s.core.presets.clear();
    s.core.geodata = kova_core::options::GeoSource::Custom {
        geoip: format!("http://geodata.test:{files_port}/geoip.dat"),
        geosite: format!("http://geodata.test:{files_port}/geosite.dat"),
    };
    // A new source is downloaded right away, which fails here like it would where GitHub
    // is blocked; the setting is saved first all the same.
    let _ = engine.update_settings(s).await;
    assert!(matches!(engine.settings().core.geodata, kova_core::options::GeoSource::Custom { .. }));
    engine.add_profile(&format!("vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Live\n"), Some("Data".into())).await.unwrap();

    let mut events = engine.subscribe();
    engine.start().await.unwrap_or_else(|e| panic!("could not connect without the routing data: {e}"));
    let st = engine.status();
    assert!(st.running && st.warning.as_deref().is_some_and(|w| w.contains("without the routing data")), "{st:?}");

    // Fetched through the server, then reconnected with every rule.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(90);
    let mut noticed = false;
    while !noticed && tokio::time::Instant::now() < deadline {
        if let Ok(Ok(kova_engine::Event::Notice { .. })) = tokio::time::timeout(Duration::from_secs(1), events.recv()).await {
            noticed = true;
        }
    }
    assert!(noticed, "the routing data never arrived through the server");
    assert!(engine.paths.cores_dir().join("geosite.dat").exists());
    let st = engine.status();
    assert!(st.running && st.warning.is_none(), "{st:?}");
    let config = std::fs::read_to_string(engine.paths.runtime_dir().join("main").join("mihomo").join("config.yaml")).unwrap();
    assert!(config.contains("GEOSITE,private,DIRECT"), "the full rules are back");

    // A subscription the profile downloads directly, from a name only the server can
    // resolve (and that no routing list sends direct): the direct try fails, and the update comes through the proxy instead.
    let sub = engine.add_profile(&format!("http://subs.kova-e2e:{files_port}/sub"), Some("Only through".into())).await.unwrap();
    engine.edit_profile(&sub.id, kova_engine::engine::ProfilePatch { via_proxy: Some(false), ..Default::default() }).await.unwrap();
    let updated = engine.update_profile(&sub.id).await.unwrap_or_else(|e| panic!("the update did not fall back to the proxy: {e}"));
    assert_eq!(updated.node_count, 1);

    engine.stop().await.unwrap();
    let _ = server.kill().await;
}

/// Anti-DPI (beta): every server connection goes through the local Xray, which sends the
/// TLS handshake in small pieces. The server here speaks VLESS over TLS, so the pieces
/// must reassemble into a handshake it accepts, and pages must still load.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn anti_dpi_carries_tls_traffic() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let xray = cores::binary_path(&cores_cache, CoreKind::Xray);
    let cert = std::process::Command::new(&xray).args(["tls", "cert", "-domain=localhost", "-json"]).output().unwrap();
    let cert: serde_json::Value = serde_json::from_slice(&cert.stdout).expect("a certificate");
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let tls_port = free_port();
    let target = target_server().await;
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "inbounds": [{ "listen": "127.0.0.1", "port": tls_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                           "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" }, "security": "tls",
                                               "tlsSettings": { "certificates": [{ "certificate": cert["certificate"], "key": cert["key"] }] } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(&xray).args(["run", "-c", server_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
    listening(&mut server, &[tls_port]).await;

    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port_pair();
    s.core.presets.clear();
    s.core.anti_dpi = true;
    engine.update_settings(s.clone()).await.unwrap();
    // The server behind a relay that records how each connection's first bytes arrive.
    let (relay, first_reads) = recording_relay(tls_port).await;
    let mut events = engine.subscribe();
    let link = format!("vless://{uuid}@127.0.0.1:{relay}?encryption=none&security=tls&sni=localhost&allowInsecure=1&type=ws&path=%2Fws#TLS");
    let profile = engine.add_profile(&link, Some("Anti-DPI".into())).await.unwrap();
    // Latency tests while disconnected go through Anti-DPI too.
    let delays = engine.test_delays(None).await.unwrap();
    assert!(delays.get("TLS").copied().flatten().is_some(), "offline latency through Anti-DPI: {delays:?}");
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
    assert!(engine.status().sidecar, "Anti-DPI runs in the Xray sidecar");

    // The server is dialled through the anti-DPI hop.
    let cfg = std::fs::read_to_string(root.path().join("runtime/main/mihomo/config.yaml")).unwrap();
    assert!(cfg.contains("dialer-proxy: \"Kova anti-DPI\""), "{cfg}");

    let client = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", s.core.mixed_port)).unwrap()).timeout(Duration::from_secs(10)).build().unwrap();
    let body = client.get(format!("http://localhost:{target}/")).send().await.expect("request through Anti-DPI").text().await.unwrap();
    assert_eq!(body, "hello from target");

    // Every connection so far started with its TLS greeting cut into records of at most
    // 200 bytes (Finalmask's fragment: 100-200 bytes, each its own TLS record, which may
    // arrive several to a read); whole, it is one record well over 1000.
    let fragmented = |r: &Vec<u8>| first_record(r).is_some_and(|n| n <= 200);
    let records = |phase: &[Vec<u8>]| phase.iter().map(|r| (first_record(r), r.len())).collect::<Vec<_>>();
    let mihomo_phase = first_reads.lock().unwrap().clone();
    assert!(!mihomo_phase.is_empty(), "no connection reached the server");
    assert!(mihomo_phase.iter().all(fragmented), "a greeting arrived whole (first record, bytes read): {:?}", records(&mihomo_phase));

    // A profile pinned to Xray: Xray itself dials the server through its anti-DPI outbound.
    let patch = kova_engine::engine::ProfilePatch { core: Some(kova_core::CorePreference::Xray), ..Default::default() };
    engine.edit_profile(&profile.id, patch).await.unwrap();
    engine.restart().await.unwrap_or_else(|e| panic!("restart with Xray failed: {e}"));
    assert_eq!(engine.status().core, Some(CoreKind::Xray));
    let cfg = std::fs::read_to_string(root.path().join("runtime/main/xray.json")).unwrap();
    assert!(cfg.contains("\"dialerProxy\": \"anti-dpi\""), "{cfg}");
    let body = client.get(format!("http://localhost:{target}/")).send().await.expect("request through Xray's Anti-DPI").text().await.unwrap();
    assert_eq!(body, "hello from target");

    // Through Xray too, and so is Kova's own check of the certificate it pins (the link
    // turns checks off).
    let xray_phase = first_reads.lock().unwrap()[mihomo_phase.len()..].to_vec();
    assert!(!xray_phase.is_empty() && xray_phase.iter().all(fragmented), "a greeting arrived whole through Xray (first record, bytes read): {:?}", records(&xray_phase));
    // And Xray had nothing deprecated to warn about in the Direct outbound.
    while let Ok(e) = events.try_recv() {
        if let kova_engine::Event::Log { message, .. } = e {
            assert!(!(message.contains("deprecated") && message.contains("Freedom")), "{message}");
        }
    }

    engine.stop().await.unwrap();
    let _ = server.kill().await;
}

/// Anti-DPI with a UDP protocol: Hysteria2 (QUIC) dialled through the local Xray's UDP.
/// The server is a Mihomo listener. First without Anti-DPI, as the baseline.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn anti_dpi_carries_hysteria2() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let xray = cores::binary_path(&cores_cache, CoreKind::Xray);
    let cert = std::process::Command::new(&xray).args(["tls", "cert", "-domain=localhost", "-json"]).output().unwrap();
    let cert: serde_json::Value = serde_json::from_slice(&cert.stdout).expect("a certificate");
    let pem = |k: &str| cert[k].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect::<Vec<_>>().join("\n") + "\n";
    let server_dir = tempfile::tempdir().unwrap();
    std::fs::write(server_dir.path().join("cert.pem"), pem("certificate")).unwrap();
    std::fs::write(server_dir.path().join("key.pem"), pem("key")).unwrap();
    let hy_port = free_port();
    let target = target_server().await;
    std::fs::write(
        server_dir.path().join("config.yaml"),
        format!(
            "mixed-port: 0\nmode: direct\nlog-level: info\nlisteners:\n  - name: hy2\n    type: hysteria2\n    listen: 127.0.0.1\n    port: {hy_port}\n    users:\n      kova: testpass\n    certificate: ./cert.pem\n    private-key: ./key.pem\n"
        ),
    )
    .unwrap();
    let dir = server_dir.path().to_str().unwrap().to_string();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Mihomo))
        .args(["-d", &dir, "-f", &format!("{dir}/config.yaml")])
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    mihomo_listening(&mut server, "hy2").await;

    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    engine.update_settings(s.clone()).await.unwrap();
    engine.add_profile(&format!("hysteria2://testpass@127.0.0.1:{hy_port}?insecure=1&sni=localhost#HY2"), Some("UDP".into())).await.unwrap();
    let client = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", s.core.mixed_port)).unwrap()).timeout(Duration::from_secs(10)).build().unwrap();

    for anti_dpi in [false, true] {
        let mut s = engine.settings();
        s.core.anti_dpi = anti_dpi;
        engine.update_settings(s).await.unwrap();
        engine.start().await.unwrap_or_else(|e| panic!("start failed (anti-DPI {anti_dpi}): {e}"));
        let body = client.get(format!("http://localhost:{target}/")).send().await.unwrap_or_else(|e| panic!("Hysteria2 with anti-DPI {anti_dpi}: {e}")).text().await.unwrap();
        assert_eq!(body, "hello from target", "anti-DPI {anti_dpi}");
        engine.stop().await.unwrap();
    }
    let _ = server.kill().await;
}

/// Android: on mobile data Kova uses the server set for it, and on Wi-Fi the usual
/// choice again, without overwriting that choice.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn mobile_data_uses_its_own_server() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let ws_port = free_port();
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                           "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray)).args(["run", "-c", server_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
    listening(&mut server, &[ws_port]).await;

    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    s.mobile_server = Some("Relay".into());
    engine.update_settings(s).await.unwrap();
    let links = format!(
        "vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Home\n\
         vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Relay\n"
    );
    engine.add_profile(&links, Some("Mobile".into())).await.unwrap();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
    engine.select(PROXY, "Home").await.unwrap();
    let now = |e: &std::sync::Arc<Engine>| {
        let e = e.clone();
        async move { e.proxies().await.unwrap().groups.into_iter().find(|g| g.name == PROXY).unwrap().now }
    };

    engine.network_changed(true).await;
    assert_eq!(now(&engine).await, "Relay", "mobile data uses its own server");
    engine.network_changed(false).await;
    assert_eq!(now(&engine).await, "Home", "Wi-Fi goes back to the usual choice");
    assert_eq!(engine.settings().selections.values().next().map(String::as_str), Some("Home"), "the usual choice is kept");

    // Connecting while on mobile data starts on its server.
    engine.network_changed(true).await;
    engine.restart().await.unwrap();
    assert_eq!(now(&engine).await, "Relay");

    // Turning the mobile-data server off in Settings while on mobile data: the usual
    // choice at once.
    let mut s = engine.settings();
    s.mobile_server = None;
    engine.update_settings(s).await.unwrap();
    assert_eq!(now(&engine).await, "Home");

    engine.stop().await.unwrap();
    let _ = server.kill().await;
}

/// Kill switch (beta): when the core dies on its own, Kova reconnects by itself, and a
/// user's Disconnect ends the hold. (The system proxy part isn't exercised: tests never
/// touch the system proxy.)
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn kill_switch_reconnects_after_a_drop() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    s.kill_switch = true;
    engine.update_settings(s).await.unwrap();
    let link = format!("vless://b831381d-6324-4d53-ad4f-8cda48b30811@127.0.0.1:{}?encryption=none&security=none&type=ws&path=%2Fws#Any", free_port());
    engine.add_profile(&link, Some("Kill switch".into())).await.unwrap();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));

    // Stop only the Mihomo this test started (the machine may be running Kova for real).
    let dir = root.path().file_name().unwrap().to_string_lossy().to_string();
    let filter = format!("Name='mihomo.exe' AND ParentProcessId={} AND CommandLine LIKE '%{dir}%'", std::process::id());
    let script = format!("Get-CimInstance Win32_Process -Filter \"{filter}\" | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}");
    let _ = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output();

    let mut dropped = false;
    let mut back = false;
    for _ in 0..60 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let running = engine.status().running;
        dropped |= !running;
        if dropped && running {
            back = true;
            break;
        }
    }
    assert!(dropped, "the drop was noticed");
    assert!(back, "the kill switch reconnected: {:?}", engine.status());

    engine.stop().await.unwrap();
    assert!(!engine.status().running);
}

/// Xray in front with LAN sharing: this computer uses the proxy port without a login,
/// the network gets the two ports above it with Kova's login, and the proxy port itself
/// can't be reached from the network.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn xray_shares_with_the_network_only_with_the_login() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let ws_port = free_port();
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray)).args(["run", "-c", server_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
    listening(&mut server, &[ws_port]).await;
    let target = target_server().await;

    // Four free ports in a row: proxy, SOCKS above it, and the two for the network.
    let seed = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().subsec_nanos() as u16;
    let base = (0..3000u16)
        .map(|i| 20000 + seed.wrapping_add(i * 4) % 12000)
        .find(|&p| (p..p + 4).all(|q| free_on("127.0.0.1", q) && free_on("0.0.0.0", q)))
        .expect("four free ports in a row");
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = base;
    s.core.allow_lan = true;
    s.core.presets.clear();
    // By address, not by name: no DNS, so a Kova running in TUN mode on this machine
    // (fake-IP answers) can't get in the way.
    s.core.custom_rules = vec![Rule::new(RuleKind::IpCidr, "127.0.0.1/32", PROXY)];
    engine.update_settings(s.clone()).await.unwrap();
    let password = engine.settings().core.local_password;
    assert!(!password.is_empty());

    let link = format!("vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Local WS");
    let profile = engine.add_profile(&link, Some("Xray LAN".into())).await.unwrap();
    engine.edit_profile(&profile.id, kova_engine::engine::ProfilePatch { core: Some(kova_core::CorePreference::Xray), ..Default::default() }).await.unwrap();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
    assert_eq!(engine.status().core, Some(CoreKind::Xray));

    let fetch = |proxy: reqwest::Proxy| async move {
        let c = reqwest::Client::builder().proxy(proxy).timeout(Duration::from_secs(10)).build().unwrap();
        c.get(format!("http://127.0.0.1:{target}/")).send().await
    };
    let url = |scheme: &str, port: u16| format!("{scheme}://127.0.0.1:{port}");

    // This computer: no login.
    let r = fetch(reqwest::Proxy::all(url("http", base)).unwrap()).await.unwrap();
    assert_eq!(r.text().await.unwrap(), "hello from target");
    // The network's HTTP port: refused without the login, works with it.
    let r = fetch(reqwest::Proxy::all(url("http", base + 2)).unwrap()).await.unwrap();
    assert_eq!(r.status(), 407, "the LAN port must ask for the login");
    let r = fetch(reqwest::Proxy::all(url("http", base + 2)).unwrap().basic_auth("kova", &password)).await.unwrap();
    assert_eq!(r.text().await.unwrap(), "hello from target");
    // The network's SOCKS port: the same.
    assert!(fetch(reqwest::Proxy::all(url("socks5h", base + 3)).unwrap()).await.is_err(), "SOCKS without the login");
    let r = fetch(reqwest::Proxy::all(format!("socks5h://kova:{password}@127.0.0.1:{}", base + 3)).unwrap()).await.unwrap();
    assert_eq!(r.text().await.unwrap(), "hello from target");

    // The open proxy port listens on loopback only: not on this machine's network address.
    let lan_ip = std::net::UdpSocket::bind("0.0.0.0:0").and_then(|u| u.connect("8.8.8.8:80").and_then(|_| u.local_addr())).map(|a| a.ip()).ok().filter(|ip| !ip.is_loopback() && !ip.is_unspecified());
    if let Some(ip) = lan_ip {
        assert!(std::net::TcpStream::connect_timeout(&(ip, base).into(), Duration::from_secs(2)).is_err(), "proxy port reachable at {ip}");
        assert!(std::net::TcpStream::connect_timeout(&(ip, base + 2).into(), Duration::from_secs(2)).is_ok(), "LAN port not reachable at {ip}");
    } else {
        eprintln!("no network address; skipped the reachability check");
    }

    engine.stop().await.unwrap();
    let _ = server.kill().await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn latency_test_streams_results_past_dead_servers() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    // One server that answers, behind 120 that never do (TEST-NET addresses).
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let ws_port = free_port();
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                           "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray)).args(["run", "-c", server_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
    listening(&mut server, &[ws_port]).await;
    let target = target_server().await;
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    s.core.test_url = format!("http://127.0.0.1:{target}/");
    engine.update_settings(s).await.unwrap();

    let mut links: Vec<String> = (1..=120).map(|i| format!("trojan://x@192.0.2.{}:443?sni=example.com#Dead {i:03}", i % 250 + 1)).collect();
    links.insert(60, format!("vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Alive"));
    engine.add_profile(&links.join("\n"), Some("Latency".into())).await.unwrap();

    let mut events = engine.subscribe();
    let started = std::time::Instant::now();
    let watcher = tokio::spawn(async move {
        loop {
            if let Ok(kova_engine::Event::Delays { delays }) = events.recv().await
                && delays.get("Alive").copied().flatten().is_some()
            {
                return started.elapsed();
            }
        }
    });
    let delays = engine.test_delays(None).await.unwrap();
    let total = started.elapsed();
    let first = tokio::time::timeout(Duration::from_secs(1), watcher).await.expect("the live result was sent").unwrap();
    eprintln!("live server's result after {first:?}; all {} servers after {total:?}", delays.len());
    assert!(delays.get("Alive").copied().flatten().is_some(), "{delays:?}");
    assert!(first < total, "the live result went out before the dead servers finished");
    let _ = server.kill().await;
}

/// Answers 204 on kept-open connections; reports the most requests one connection carried.
async fn keepalive_target() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let conns = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = conns.clone();
    tokio::spawn(async move {
        while let Ok((c, _)) = l.accept().await {
            let counted = counted.clone();
            tokio::spawn(async move {
                use tokio::io::AsyncBufReadExt;
                let mut served = 0;
                let mut c = tokio::io::BufReader::new(c);
                let mut line = String::new();
                loop {
                    line.clear();
                    match c.read_line(&mut line).await {
                        Ok(0) | Err(_) => return,
                        Ok(_) if line == "\r\n" => {
                            if c.get_mut().write_all(b"HTTP/1.1 204 No Content\r\n\r\n").await.is_err() {
                                return;
                            }
                            served += 1;
                            counted.fetch_max(served, std::sync::atomic::Ordering::SeqCst);
                        }
                        Ok(_) => {}
                    }
                }
            });
        }
    });
    (port, conns)
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn quality_check_goes_through_the_proxy() {
    let cores_cache = ensure_cores().await;
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    for core in [kova_core::CorePreference::Mihomo, kova_core::CorePreference::Xray] {
        let root = tempfile::tempdir().unwrap();
        let engine = Engine::new(root.path()).unwrap();
        for entry in std::fs::read_dir(&cores_cache).unwrap() {
            let e = entry.unwrap();
            if e.path().is_file() {
                std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
            }
        }
        let ws_port = free_port();
        let server_dir = tempfile::tempdir().unwrap();
        let server_cfg = server_dir.path().join("server.json");
        std::fs::write(
            &server_cfg,
            serde_json::json!({
                "log": { "loglevel": "warning" },
                "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                               "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
                "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
            })
            .to_string(),
        )
        .unwrap();
        let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray)).args(["run", "-c", server_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
        listening(&mut server, &[ws_port]).await;
        let (target, reached) = keepalive_target().await;
        let mut s = engine.settings();
        s.system_proxy = false;
        s.core.mixed_port = free_port_pair();
        s.core.presets.clear();
        s.core.test_url = format!("http://127.0.0.1:{target}/generate_204");
        // Everything through the server, the local test address too.
        s.core.mode = kova_core::options::Mode::Global;
        engine.update_settings(s).await.unwrap();
        let profile = engine.add_profile(&format!("vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Only"), Some("Quality".into())).await.unwrap();
        engine.edit_profile(&profile.id, kova_engine::engine::ProfilePatch { core: Some(core), ..Default::default() }).await.unwrap();
        engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));

        let q = engine.check_quality().await.unwrap();
        eprintln!("{core:?} through the server: {q:?}");
        assert!(q.proxied);
        assert_eq!((q.sent, q.answered, q.loss), (10, 10, 0.0));
        assert!(q.connect.is_some() && q.median.is_some() && q.jitter.is_some());
        // The setup and all ten requests went over one tunnel to the target.
        // (The core's own health checks open connections of their own.)
        assert_eq!(reached.load(std::sync::atomic::Ordering::SeqCst), 11, "{core:?}");

        // With the server gone, the proxy port still answers, but only with errors: all lost.
        let _ = server.kill().await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let gone = engine.check_quality().await.unwrap();
        eprintln!("{core:?} server gone: {gone:?}");
        assert_eq!((gone.answered, gone.loss), (0, 100.0));
        engine.stop().await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn combined_profiles_and_protocol_filter() {
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let ws_port = free_port();
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                           "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(cores::binary_path(&cores_cache, CoreKind::Xray)).args(["run", "-c", server_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
    listening(&mut server, &[ws_port]).await;
    let target = target_server().await;
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    s.core.mode = kova_core::options::Mode::Global;
    engine.update_settings(s).await.unwrap();

    let live = |name: &str| format!("vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#{name}");
    let a = engine.add_profile(&live("Same"), Some("Provider A".into())).await.unwrap();
    let b = engine.add_profile(&format!("{}\ntrojan://x@192.0.2.1:443?sni=example.com#Same\n{}", live("Other"), "ss://YWVzLTEyOC1nY206eA@192.0.2.2:8388#Shadow"), Some("Provider B".into())).await.unwrap();
    let c = engine.add_profile(&live("Left out"), Some("Provider C".into())).await.unwrap();

    // Combined: A and B, not C. The second "Same" gets its profile's name.
    let mut s = engine.settings();
    s.combined_skip = vec![c.id.clone()];
    engine.update_settings(s).await.unwrap();
    engine.set_active_profile(kova_engine::engine::COMBINED).await.unwrap();
    let mut names: Vec<String> = engine.profile_nodes(kova_engine::engine::COMBINED).unwrap().into_iter().map(|n| n.name).collect();
    names.sort();
    assert_eq!(names, ["Other", "Same", "Same · Provider B", "Shadow"]);

    // Hiding Trojan and Shadowsocks leaves the two VLESS servers in the running core.
    let mut s = engine.settings();
    s.core.hidden_protocols = vec!["Trojan".into(), "Shadowsocks".into()];
    engine.update_settings(s).await.unwrap();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
    let snap = engine.proxies().await.unwrap();
    let mut running: Vec<&str> = snap.proxies.iter().filter(|(_, p)| ["Vless", "Trojan", "Shadowsocks"].contains(&p.kind.as_str())).map(|(n, _)| n.as_str()).collect();
    running.sort();
    assert_eq!(running, ["Other", "Same"], "{snap:?}");

    // Both combined servers carry traffic.
    let main = snap.groups.iter().find(|g| g.name == PROXY).map(|g| g.name.clone()).unwrap();
    for name in ["Same", "Other"] {
        engine.select(&main, name).await.unwrap();
        let c = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", engine.status().mixed_port)).unwrap()).timeout(Duration::from_secs(10)).build().unwrap();
        let body = c.get(format!("http://127.0.0.1:{target}/")).send().await.unwrap().text().await.unwrap();
        assert_eq!(body, "hello from target", "through {name}");
    }

    // Updating a combined profile's content restarts the combined list with it.
    engine.save_profile_content(&a.id, &live("Renamed")).await.unwrap();
    let mut names: Vec<String> = engine.profile_nodes(kova_engine::engine::COMBINED).unwrap().into_iter().map(|n| n.name).collect();
    names.sort();
    assert_eq!(names, ["Other", "Renamed", "Same", "Shadow"]);
    let _ = b;
    engine.stop().await.unwrap();
    let _ = server.kill().await;
}

/// A subscription can't make Mihomo trust a certificate authority it brings; a local
/// profile, the user's own config, can. The same config either way, with a server whose
/// certificate nothing else vouches for. Native Xray also uses an authority
/// approved for a local profile.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn only_a_local_profile_adds_a_certificate_authority() {
    assert!(std::env::var_os("KOVA_FORCE_SERVICE").is_none(), "unset KOVA_FORCE_SERVICE for this test");
    let cores_cache = ensure_cores().await;
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for file in [cores::binary_name(CoreKind::Mihomo), cores::binary_name(CoreKind::Xray), "geoip.dat", "geosite.dat"] {
        std::fs::copy(cores_cache.join(file), engine.paths.cores_dir().join(file)).unwrap();
    }
    let xray = cores::binary_path(&cores_cache, CoreKind::Xray);
    let cert = std::process::Command::new(&xray).args(["tls", "cert", "-domain=localhost", "-json"]).output().unwrap();
    let cert: serde_json::Value = serde_json::from_slice(&cert.stdout).expect("a certificate");
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let tls_port = free_port();
    let server_dir = tempfile::tempdir().unwrap();
    let server_cfg = server_dir.path().join("server.json");
    std::fs::write(
        &server_cfg,
        serde_json::json!({
            "log": { "loglevel": "warning" },
            "inbounds": [{ "listen": "127.0.0.1", "port": tls_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                           "streamSettings": { "network": "tcp", "security": "tls",
                                               "tlsSettings": { "certificates": [{ "certificate": cert["certificate"], "key": cert["key"] }] } } }],
            "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
        })
        .to_string(),
    )
    .unwrap();
    let mut server = tokio::process::Command::new(&xray).args(["run", "-c", server_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
    listening(&mut server, &[tls_port]).await;
    let target = target_server().await;

    let (base, pages) = pages_server().await;
    // An update of the subscription, fetched while connected, must not go through that server.
    let pages_port = base.rsplit(':').next().unwrap();
    let authority: String = cert["certificate"].as_array().unwrap().iter().map(|l| format!("      {}\n", l.as_str().unwrap())).collect();
    let config = format!(
        "tls:\n  custom-certifactes:\n    - |\n{authority}proxies:\n  - {{name: Signed, type: vless, server: 127.0.0.1, port: {tls_port}, uuid: {uuid}, network: tcp, tls: true, servername: localhost}}\nproxy-groups:\n  - {{name: Proxy, type: select, proxies: [Signed]}}\nrules:\n  - DST-PORT,{pages_port},DIRECT\n  - MATCH,Proxy\n"
    );
    pages.lock().unwrap().insert("/sub", config.clone());

    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.tun.enabled = false;
    s.core.mixed_port = free_port_pair();
    s.core.presets.clear();
    s.core.test_url = format!("http://localhost:{target}/");
    engine.update_settings(s.clone()).await.unwrap();
    let subscription = engine.add_profile(&format!("{base}/sub"), Some("subscription".into())).await.unwrap();
    let kova_engine::engine::ProfileImport::NeedsConsent(local) = engine.begin_profile_import(&config, Some("mine".into())).await.unwrap() else {
        panic!("this configuration supplies an authority");
    };
    assert_eq!(local.authorities(), 1);
    let local = engine.finish_profile_import(local, true).await.unwrap();

    let client = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", s.core.mixed_port)).unwrap()).timeout(Duration::from_secs(10)).build().unwrap();
    let mut events = engine.subscribe();
    // What Kova itself logged since the last look, and whether that says the authority
    // was left out.
    let mut logged = move || {
        let mut said = Vec::new();
        loop {
            match events.try_recv() {
                Ok(kova_engine::Event::Log { source, level, message }) if source == "kova" => said.push((level, message)),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty | tokio::sync::broadcast::error::TryRecvError::Closed) => break,
                _ => {}
            }
        }
        let left_out = said.iter().any(|(level, message)| level == "warning" && message.contains("certificate authorities"));
        (left_out, said)
    };
    for (profile, trusted) in [(&subscription, false), (&local, true)] {
        engine.set_active_profile(&profile.id).await.unwrap();
        logged();
        // The latency test while disconnected runs a Mihomo of its own.
        let delays = engine.test_delays(None).await.unwrap();
        assert_eq!(delays.get("Signed").copied().flatten().is_some(), trusted, "{}: latency test: {delays:?}", profile.name);
        let (left_out, said) = logged();
        assert_eq!(left_out, !trusted, "{}: latency test: {said:?}", profile.name);

        engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
        let (left_out, said) = logged();
        assert_eq!(left_out, !trusted, "{}: connect: {said:?}", profile.name);
        let response = client.get(format!("http://localhost:{target}/")).send().await;
        let body = match response.and_then(|r| r.error_for_status()) {
            Ok(r) => r.text().await.ok(),
            Err(_) => None,
        };
        assert_eq!(body.as_deref() == Some("hello from target"), trusted, "{}: {body:?}", profile.name);
        let written = std::fs::read_to_string(root.path().join("runtime/main/mihomo/config.yaml")).unwrap();
        assert_eq!(written.contains("custom-certifactes"), trusted, "{written}");
        if !trusted {
            // A changed subscription loaded into the running core says so too.
            pages.lock().unwrap().insert("/sub", config.replace("  - MATCH,Proxy\n", "  - DOMAIN,kova.invalid,REJECT\n  - MATCH,Proxy\n"));
            logged();
            engine.update_profile(&profile.id).await.unwrap();
            let (left_out, said) = logged();
            assert!(left_out && said.iter().any(|(_, m)| m == "the change was applied without reconnecting"), "{said:?}");
        }
        engine.stop().await.unwrap();
    }
    let config = serde_json::json!({
        "outbounds": [{
            "tag": "Signed",
            "protocol": "vless",
            "settings": { "vnext": [{
                "address": "127.0.0.1", "port": tls_port, "users": [{ "id": uuid, "encryption": "none" }]
            }] },
            "streamSettings": {
                "network": "tcp", "security": "tls",
                "tlsSettings": {
                    "serverName": "localhost", "disableSystemRoot": true,
                    "certificates": [{ "usage": "verify", "certificate": cert["certificate"] }]
                }
            }
        }]
    }).to_string();
    let kova_engine::engine::ProfileImport::NeedsConsent(local) = engine.begin_profile_import(&config, Some("local Xray".into())).await.unwrap() else {
        panic!("this configuration supplies an Xray authority");
    };
    assert_eq!(local.authorities(), 1);
    let local = engine.finish_profile_import(local, true).await.unwrap();
    let patch = kova_engine::engine::ProfilePatch { core: Some(kova_core::CorePreference::Xray), ..Default::default() };
    engine.edit_profile(&local.id, patch).await.unwrap();
    engine.set_active_profile(&local.id).await.unwrap();
    engine.select(PROXY, "Signed").await.unwrap();
    let mut s = engine.settings();
    s.core.mode = Mode::Global;
    engine.update_settings(s).await.unwrap();
    engine.start().await.expect("start native Xray with the approved profile");
    let status = engine.status();
    assert_eq!(status.core, Some(CoreKind::Xray));
    assert!(!status.tun_active && !status.system_proxy_active);

    // Check the generated route so a direct connection cannot satisfy the HTTP assertion.
    let config: serde_json::Value = serde_json::from_slice(&std::fs::read(root.path().join("runtime/main/xray.json")).unwrap()).unwrap();
    assert_eq!(config["routing"]["rules"][0]["outboundTag"], kova_core::gen_xray::node_tag("Signed"));
    let body = client.get(format!("http://127.0.0.1:{target}/")).send().await
        .expect("request through native Xray").error_for_status().unwrap().text().await.unwrap();
    assert_eq!(body, "hello from target");
    engine.stop().await.unwrap();
    let _ = server.kill().await;
}

/// A SOCKS5 server without a login: stands in for a remote server.
async fn socks_server() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut head = [0u8; 2];
                s.read_exact(&mut head).await.ok()?;
                let mut methods = vec![0u8; head[1] as usize];
                s.read_exact(&mut methods).await.ok()?;
                s.write_all(&[5, 0]).await.ok()?;
                let mut request = [0u8; 4];
                s.read_exact(&mut request).await.ok()?;
                let host = match request[3] {
                    1 => {
                        let mut ip = [0u8; 4];
                        s.read_exact(&mut ip).await.ok()?;
                        std::net::Ipv4Addr::from(ip).to_string()
                    }
                    3 => {
                        let mut len = [0u8; 1];
                        s.read_exact(&mut len).await.ok()?;
                        let mut name = vec![0u8; len[0] as usize];
                        s.read_exact(&mut name).await.ok()?;
                        String::from_utf8(name).ok()?
                    }
                    _ => return None,
                };
                let mut target_port = [0u8; 2];
                s.read_exact(&mut target_port).await.ok()?;
                // `localhost` may mean ::1 here; the test targets listen on IPv4.
                let host = if host == "localhost" { "127.0.0.1".to_string() } else { host };
                let mut out = tokio::net::TcpStream::connect((host.as_str(), u16::from_be_bytes(target_port))).await.ok()?;
                s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
                tokio::io::copy_bidirectional(&mut s, &mut out).await.ok()
            });
        }
    });
    port
}

/// Sends back whatever it gets, for as long as the connection lasts.
async fn echo_server() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let (mut r, mut w) = s.split();
                let _ = tokio::io::copy(&mut r, &mut w).await;
            });
        }
    });
    port
}

type Pages = std::sync::Arc<std::sync::Mutex<std::collections::HashMap<&'static str, String>>>;

/// A subscription's server, whose pages the test changes.
async fn pages_server() -> (String, Pages) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", l.local_addr().unwrap());
    let pages = Pages::default();
    let served = pages.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let mut buf = vec![0; 4096];
            let n = s.read(&mut buf).await.unwrap_or(0);
            let request = String::from_utf8_lossy(&buf[..n]).into_owned();
            // Through Kova's proxy the request line may carry the whole address.
            let target = request.split_whitespace().nth(1).unwrap_or_default();
            let path = target.strip_prefix("http://").and_then(|t| t.find('/').map(|i| &t[i..])).unwrap_or(target);
            let body = served.lock().unwrap().get(path).cloned().unwrap_or_default();
            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
        }
    });
    (base, pages)
}

/// An open connection to `host:port` through the proxy port.
async fn tunnel(proxy: u16, host: &str, port: u16) -> tokio::net::TcpStream {
    let mut s = tokio::net::TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    s.write_all(format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n").as_bytes()).await.unwrap();
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        if s.read(&mut byte).await.unwrap_or(0) == 0 {
            break;
        }
        head.push(byte[0]);
    }
    s
}

/// Whether the connection still carries data both ways.
async fn alive(s: &mut tokio::net::TcpStream) -> bool {
    let ping = async {
        s.write_all(b"ping").await.ok()?;
        let mut back = [0u8; 4];
        s.read_exact(&mut back).await.ok()?;
        Some(&back == b"ping")
    };
    tokio::time::timeout(Duration::from_secs(3), ping).await.ok().flatten() == Some(true)
}

/// Whether `events` say a change was applied without reconnecting since the last look.
fn applied_live(events: &mut tokio::sync::broadcast::Receiver<kova_engine::Event>) -> bool {
    let mut applied = false;
    loop {
        match events.try_recv() {
            Ok(kova_engine::Event::Log { source, message, .. }) => {
                if source == "kova" {
                    eprintln!("kova: {message}");
                }
                applied |= message == "the change was applied without reconnecting";
            }
            Err(tokio::sync::broadcast::error::TryRecvError::Empty | tokio::sync::broadcast::error::TryRecvError::Closed) => return applied,
            _ => {}
        }
    }
}

/// [`Engine::start`]; one that fails shows what there is to go by: the error, the engine's
/// status and what Kova and the cores logged since `events` was last read.
async fn start_or_explain(engine: &Engine, events: &mut tokio::sync::broadcast::Receiver<kova_engine::Event>) {
    let Err(e) = engine.start().await else { return };
    // The cores' last lines are read on other tasks.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut log = Vec::new();
    loop {
        match events.try_recv() {
            Ok(kova_engine::Event::Log { source, level, message }) => log.push(format!("{source} {level}: {message}")),
            Err(tokio::sync::broadcast::error::TryRecvError::Empty | tokio::sync::broadcast::error::TryRecvError::Closed) => break,
            _ => {}
        }
    }
    panic!("start failed: {e}\nstatus: {:?}\nlog:\n{}", engine.status(), log.join("\n"));
}

/// Rule changes and subscription updates reach a running Mihomo without a restart: new
/// connections follow the new rules, and open ones stay unless their route is gone. Closed
/// are those through a server that went away or changed and, when the rules changed, those
/// the catch-all routed and those whose rule is gone or now comes after one that takes
/// them. Mihomo itself closes those through a proxy provider's servers whenever it loads a
/// config.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real processes"]
async fn rules_and_servers_change_without_a_restart() {
    let cores_cache = cache_dir();
    if cores::installed_version(&cores_cache, CoreKind::Mihomo).is_none() || !cores_cache.join("geosite.dat").exists() {
        ensure_cores().await;
    }
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for file in [cores::binary_name(CoreKind::Mihomo), "geoip.dat", "geosite.dat"] {
        std::fs::copy(cores_cache.join(file), engine.paths.cores_dir().join(file)).unwrap();
    }
    let mut events = engine.subscribe();

    let (first, second) = (socks_server().await, socks_server().await);
    // Connections to `echo` as 127.0.0.1 go direct, as localhost through the profile's own
    // server; those to `provided_echo` through a server of its proxy provider; those to
    // `game` go direct by a rule of their own.
    let (echo, provided_echo, game) = (echo_server().await, echo_server().await, echo_server().await);
    let (base, pages) = pages_server().await;
    let server = |name: &str, port: u16| format!("  - {{name: {name}, type: socks5, server: 127.0.0.1, port: {port}}}\n");
    let config = |own: &str, rules: &str| {
        format!("proxies:\n{own}proxy-providers:\n  Mine: {{type: http, url: '{base}/p', interval: 3600}}\nproxy-groups:\n  - {{name: Proxy, type: select, proxies: [I1, DIRECT]}}\n  - {{name: ViaProvider, type: select, use: [Mine]}}\n  - {{name: Other, type: select, proxies: [DIRECT, REJECT]}}\nrules:\n{rules}  - DOMAIN,localhost,Proxy\n  - DST-PORT,{game},DIRECT\n  - DST-PORT,{provided_echo},ViaProvider\n  - MATCH,DIRECT\n")
    };
    let set = |path: &'static str, body: String| {
        pages.lock().unwrap().insert(path, body);
    };
    set("/sub", config(&server("I1", first), ""));
    set("/p", format!("proxies:\n{}{}", server("S1", first), server("S2", second)));

    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    engine.update_settings(s.clone()).await.unwrap();
    let profile = engine.add_profile(&format!("{base}/sub"), Some("live".into())).await.unwrap();
    start_or_explain(&engine, &mut events).await;
    engine.select("Other", "REJECT").await.unwrap();
    let port = s.core.mixed_port;

    let mut direct = tunnel(port, "127.0.0.1", echo).await;
    let mut own = tunnel(port, "localhost", echo).await;
    let mut provided = tunnel(port, "127.0.0.1", provided_echo).await;
    let mut ruled = tunnel(port, "127.0.0.1", game).await;
    assert!(alive(&mut direct).await && alive(&mut own).await && alive(&mut provided).await && alive(&mut ruled).await);
    applied_live(&mut events);

    // A rule of the user's own that matches none of them: loaded live. What the
    // catch-all routed ends; connections whose rule stays do not.
    s.core.custom_rules = vec![Rule::new(RuleKind::DomainSuffix, "blocked.example", "REJECT")];
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events), "the rule change was not loaded live: {:?}", engine.status());
    assert!(!alive(&mut direct).await, "a connection the catch-all routed stays");
    assert!(alive(&mut ruled).await, "the direct connection with its own rule was cut");
    assert!(alive(&mut own).await, "the proxied connection was cut");
    eprintln!("through the provider's server after a reload: alive {}", alive(&mut provided).await);

    // One that takes them: it ends them although their own rule is still there, and it
    // decides new connections.
    s.core.custom_rules = vec![Rule::new(RuleKind::IpCidr, "127.0.0.1/32", "REJECT")];
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events), "the rule change was not loaded live: {:?}", engine.status());
    assert!(!alive(&mut ruled).await, "the new rule does not end the connection it takes");
    assert!(!alive(&mut tunnel(port, "127.0.0.1", echo).await).await, "the new rule does not apply");
    let other = engine.proxies().await.unwrap().groups.into_iter().find(|g| g.name == "Other").unwrap().now;
    assert_eq!(other, "REJECT", "the chosen server is kept");

    s.core.custom_rules.clear();
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events));
    assert!(alive(&mut tunnel(port, "127.0.0.1", echo).await).await, "the rule is still there");
    let mut ruled = tunnel(port, "127.0.0.1", game).await;
    let mut own = tunnel(port, "localhost", echo).await;
    assert!(alive(&mut ruled).await && alive(&mut own).await);

    // Presets (rules from the routing data, and their resolvers) and torrent rules.
    s.core.presets = vec![Preset::DirectRu, Preset::BlockAds];
    s.core.torrent = Some(TorrentRoute::Block);
    s.core.auto_tolerance = 200;
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events), "presets were not loaded live: {:?}", engine.status());
    // The ad list can't be read from here, and it blocks: a connection with a name that
    // it is now ahead of ends. One made to an address can't be in a list of names.
    assert!(alive(&mut ruled).await, "the direct connection with its own rule was cut");
    assert!(!alive(&mut own).await, "a connection a new block list may cover stays");

    // After a mode change the rules still load live.
    s.core.mode = Mode::Global;
    engine.update_settings(s.clone()).await.unwrap();
    s.core.mode = Mode::Rule;
    engine.update_settings(s.clone()).await.unwrap();
    let mut direct = tunnel(port, "127.0.0.1", echo).await;
    let mut own = tunnel(port, "localhost", echo).await;
    let mut ruled = tunnel(port, "127.0.0.1", game).await;
    assert!(alive(&mut direct).await && alive(&mut own).await && alive(&mut ruled).await);
    applied_live(&mut events);
    // Rules taken away: the others keep their connections.
    s.core.torrent = None;
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events));
    assert!(alive(&mut own).await && alive(&mut ruled).await);
    assert!(!alive(&mut direct).await, "a connection the catch-all routed stays");

    // An update that changes rules only, with one that takes neither.
    set("/sub", config(&server("I1", first), "  - DOMAIN-SUFFIX,blocked.example,REJECT\n"));
    engine.update_profile(&profile.id).await.unwrap();
    assert!(applied_live(&mut events), "the update was not loaded live: {:?}", engine.status());
    assert!(alive(&mut own).await && alive(&mut ruled).await);

    // A new rule sends the name elsewhere: its connection ends, although its old rule
    // is still there.
    set("/sub", config(&server("I1", first), "  - DOMAIN,localhost,DIRECT\n"));
    engine.update_profile(&profile.id).await.unwrap();
    assert!(applied_live(&mut events), "the update was not loaded live: {:?}", engine.status());
    assert!(!alive(&mut own).await, "a connection keeps a route the rules no longer give it");
    assert!(alive(&mut ruled).await, "the direct connection with its own rule was cut");
    set("/sub", config(&server("I1", first), ""));
    engine.update_profile(&profile.id).await.unwrap();
    assert!(applied_live(&mut events));
    let mut own = tunnel(port, "localhost", echo).await;
    let mut direct = tunnel(port, "127.0.0.1", echo).await;
    assert!(alive(&mut own).await && alive(&mut direct).await);

    // The same name, another server: its connections end, others stay. The rules are
    // the same, so what the catch-all routed stays too.
    set("/sub", config(&server("I1", second), ""));
    engine.update_profile(&profile.id).await.unwrap();
    assert!(applied_live(&mut events), "the update was not loaded live: {:?}", engine.status());
    assert!(!alive(&mut own).await, "a connection stays on a server that changed");
    assert!(alive(&mut direct).await && alive(&mut ruled).await, "a direct connection was cut");
    assert!(alive(&mut tunnel(port, "localhost", echo).await).await, "no way through the changed server");

    // The provider withdraws the server in use.
    let mut provided = tunnel(port, "127.0.0.1", provided_echo).await;
    assert!(alive(&mut provided).await);
    set("/p", format!("proxies:\n{}", server("S2", second)));
    engine.update_profile(&profile.id).await.unwrap();
    assert!(applied_live(&mut events), "the update was not loaded live: {:?}", engine.status());
    assert!(!alive(&mut provided).await, "a connection stays on a server that was removed");
    assert!(alive(&mut direct).await, "the direct connection was cut");
    assert!(alive(&mut tunnel(port, "127.0.0.1", provided_echo).await).await, "no way through the remaining server");

    // A group defined otherwise: what goes through it ends, also where it exits direct.
    // Direct connections that don't go through it stay.
    engine.select("Proxy", "DIRECT").await.unwrap();
    let mut grouped = tunnel(port, "localhost", echo).await;
    assert!(alive(&mut grouped).await);
    set("/sub", config(&server("I1", second), "").replace("proxies: [I1, DIRECT]", "proxies: [I1, DIRECT, REJECT]"));
    engine.update_profile(&profile.id).await.unwrap();
    assert!(applied_live(&mut events), "the update was not loaded live: {:?}", engine.status());
    assert!(!alive(&mut grouped).await, "a connection stays on a group that was changed");
    assert!(alive(&mut direct).await && alive(&mut ruled).await, "a direct connection was cut");
    engine.select("Proxy", "I1").await.unwrap();

    // Anything else starts the core over.
    let mut changed = s.clone();
    changed.core.mixed_port = free_port();
    engine.update_settings(changed.clone()).await.unwrap();
    assert!(!applied_live(&mut events));
    assert!(engine.status().running);
    assert!(!alive(&mut direct).await);
    let port = changed.core.mixed_port;
    assert!(alive(&mut tunnel(port, "127.0.0.1", echo).await).await);

    // A config Mihomo refuses is not left half applied: Kova reconnects, which reports it.
    set("/sub", config(&server("I1", second), "  - GEOSITE,no-such-list,REJECT\n"));
    let refused = engine.update_profile(&profile.id).await;
    assert!(refused.is_err(), "{refused:?}");
    assert!(!applied_live(&mut events));
    assert!(!engine.status().running);
    engine.stop().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs pinned Mihomo"]
async fn specific_server_rule_falls_back_to_proxy_after_removal() {
    assert!(std::env::var_os("KOVA_FORCE_SERVICE").is_none(), "unset KOVA_FORCE_SERVICE for this test");
    let cores_cache = cache_dir();
    let pinned = cores::pinned_tag(CoreKind::Mihomo);
    if cores::installed_version(&cores_cache, CoreKind::Mihomo).as_deref().map(|v| v.trim_start_matches('v')) != Some(pinned.trim_start_matches('v'))
        || !cores_cache.join("geosite.dat").is_file() || !cores_cache.join("geoip.dat").is_file()
    {
        ensure_cores().await;
    }
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for file in [cores::binary_name(CoreKind::Mihomo), "geoip.dat", "geosite.dat"] {
        std::fs::copy(cores_cache.join(file), engine.paths.cores_dir().join(file)).unwrap();
    }

    let (picked, remaining) = (socks_server().await, socks_server().await);
    let (base, pages) = pages_server().await;
    let config = |extra: &str| format!("proxies:\n{extra}  - {{name: Remaining, type: socks5, server: 127.0.0.1, port: {remaining}}}\n\
         proxy-groups:\n  - {{name: Proxy, type: select, proxies: [Remaining]}}\nrules:\n  - MATCH,DIRECT\n");
    let set = |body| pages.lock().unwrap().insert("/sub", body);
    set(config(&format!("  - {{name: Picked, type: socks5, server: 127.0.0.1, port: {picked}}}\n")));

    let mut s = engine.settings();
    s.system_proxy = false;
    s.auto_switch = false;
    s.core.tun.enabled = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    let port = s.core.mixed_port;
    engine.update_settings(s).await.unwrap();
    let profile = engine.add_profile(&format!("{base}/sub"), Some("Removal".into())).await.unwrap();
    let choices = engine.rule_servers().unwrap();
    let (id, label) = choices.iter().find(|(_, name)| name.as_str() == "Picked").unwrap();
    let rule = Rule { server: Some(format!("{id}/{label}")), ..Rule::new(RuleKind::IpCidr, "127.0.0.1/32", PROXY) };
    let mut s = engine.settings();
    s.core.custom_rules = vec![rule.clone()];
    engine.update_settings(s).await.unwrap();
    start_or_explain(&engine, &mut engine.subscribe()).await;
    let status = engine.status();
    assert_eq!(status.core, Some(CoreKind::Mihomo));
    assert!(!status.tun_active && !status.system_proxy_active);

    let check_route = async |echo: u16, expected: &[&str]| {
        let echo_port = echo.to_string();
        let mut connection = tokio::time::timeout(Duration::from_secs(5), tunnel(port, "127.0.0.1", echo)).await.unwrap();
        assert!(alive(&mut connection).await);
        let snapshot = engine.connections().await.unwrap();
        let route = snapshot.connections.iter().find(|c| c.port == echo_port).expect("live echo connection");
        assert_eq!(route.chains, expected);
    };
    check_route(echo_server().await, &["Picked"]).await;

    set(config(""));
    engine.update_profile(&profile.id).await.unwrap();
    assert!(!engine.rule_servers().unwrap().contains_key(id));
    check_route(echo_server().await, &[PROXY, "Remaining"]).await;
    // The fallback changes the running route. The saved rule still labels Picked.
    assert_eq!(engine.settings().core.custom_rules, [rule]);
    engine.stop().await.unwrap();
}

/// The server of a rule list that takes `delay` over every answer, or never gives one.
async fn list_server(delay: Option<Duration>) -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            tokio::spawn(async move {
                let _ = s.read(&mut [0; 4096]).await;
                let Some(delay) = delay else { return std::future::pending().await };
                tokio::time::sleep(delay).await;
                let body = "payload:\n  - '+.kova-e2e.invalid'\n";
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    port
}

/// Mihomo answers on its controller and opens its proxy port before it carries traffic:
/// first it loads the providers, and closes whatever comes in meanwhile. A connect returns
/// once requests work, in every mode; one that would wait too long goes on with a warning,
/// which goes once traffic is carried; a disconnect does not wait. A rule list on this
/// computer is one Mihomo may download for a profile of the user's own.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real processes"]
async fn a_connect_returns_once_mihomo_carries_traffic() {
    let cores_cache = cache_dir();
    if cores::installed_version(&cores_cache, CoreKind::Mihomo).is_none() || !cores_cache.join("geosite.dat").exists() {
        ensure_cores().await;
    }
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for file in [cores::binary_name(CoreKind::Mihomo), "geoip.dat", "geosite.dat"] {
        std::fs::copy(cores_cache.join(file), engine.paths.cores_dir().join(file)).unwrap();
    }
    let (server, echo) = (socks_server().await, echo_server().await);
    let config = |list: u16| {
        format!("proxies:\n  - {{name: S, type: socks5, server: 127.0.0.1, port: {server}}}\nproxy-groups:\n  - {{name: Sel, type: select, proxies: [S]}}\nrule-providers:\n  late: {{type: http, behavior: domain, url: 'http://127.0.0.1:{list}/list', interval: 0}}\nrules:\n  - RULE-SET,late,REJECT\n  - MATCH,Sel\n")
    };
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    engine.update_settings(s.clone()).await.unwrap();
    let port = s.core.mixed_port;
    let delay = Duration::from_secs(4);
    let works = async || alive(&mut tunnel(port, "127.0.0.1", echo).await).await;

    for mode in [Mode::Rule, Mode::Global, Mode::Direct] {
        // An address of its own, so Mihomo has no copy of the list yet.
        let list = list_server(Some(delay)).await;
        let profile = engine.add_profile(&config(list), Some(format!("{mode:?}"))).await.unwrap();
        engine.set_active_profile(&profile.id).await.unwrap();
        s = engine.settings();
        s.core.mode = mode;
        engine.update_settings(s.clone()).await.unwrap();
        let began = std::time::Instant::now();
        engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
        let took = began.elapsed();
        assert!(works().await, "{mode:?}: connected after {took:?}, but a request fails: {:?}", engine.status());
        assert!(took >= delay, "{mode:?}: {took:?}");
        assert_eq!(engine.status().warning, None, "{mode:?}");

        // Loading a config suspends Mihomo the same way, but its controller answers only
        // once that is over: a change loaded without a restart needs no wait of its own.
        if mode == Mode::Rule {
            let running = std::fs::read_to_string(engine.paths.runtime_dir().join("main").join("mihomo").join("config.yaml")).unwrap();
            let other = list_server(Some(delay)).await;
            let changed = running.replace(&format!("127.0.0.1:{list}/list"), &format!("127.0.0.1:{other}/list"));
            assert_ne!(changed, running);
            let began = std::time::Instant::now();
            engine.mihomo().await.unwrap().reload(&changed).await.unwrap();
            assert!(began.elapsed() >= delay, "{:?}", began.elapsed());
            assert!(works().await, "the config is loaded, but a request fails");
        }
        engine.stop().await.unwrap();
    }

    // A list that gets no answer holds Mihomo for the 20 s it gives a download. A connect
    // that waits less goes on, says so, and takes that back once requests work.
    let profile = engine.add_profile(&config(list_server(None).await), Some("Never".into())).await.unwrap();
    engine.set_active_profile(&profile.id).await.unwrap();
    s = engine.settings();
    s.core.mode = Mode::Rule;
    engine.update_settings(s.clone()).await.unwrap();
    let wait = Duration::from_secs(3);
    engine.set_ready_wait(wait);
    let began = std::time::Instant::now();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
    let took = began.elapsed();
    assert!(took >= wait && took < Duration::from_secs(15), "{took:?}");
    let st = engine.status();
    assert!(st.running && st.error.is_none() && st.warning.as_deref().is_some_and(|w| w.starts_with("Mihomo is still getting ready")), "{st:?}");
    assert!(!works().await, "Mihomo carried traffic before it had given up on the list");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    while engine.status().warning.is_some() {
        assert!(tokio::time::Instant::now() < deadline, "the warning stays: {:?}", engine.status());
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    assert!(works().await, "the warning went, but a request fails");
    engine.stop().await.unwrap();

    // A disconnect during the wait ends the connect at once.
    engine.set_ready_wait(Duration::from_secs(60));
    let connecting = tokio::spawn({
        let engine = engine.clone();
        async move { engine.start().await }
    });
    // Until the proxy port is open: the wait is on.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err() {
        assert!(tokio::time::Instant::now() < deadline, "Mihomo did not open the proxy port");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(engine.status().busy && !engine.status().running, "{:?}", engine.status());
    tokio::time::timeout(Duration::from_secs(5), engine.stop()).await.expect("a disconnect does not wait").unwrap();
    connecting.await.unwrap().unwrap();
    let st = engine.status();
    assert!(!st.running && !st.busy && st.error.is_none(), "{st:?}");
    // The core of a cancelled connect is killed, which can take Windows a moment.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while matches!(tokio::time::timeout(Duration::from_millis(500), tokio::net::TcpStream::connect(("127.0.0.1", port))).await, Ok(Ok(_))) {
        assert!(tokio::time::Instant::now() < deadline, "the core still listens");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// The proxy port is open before Mihomo carries traffic, so a core can end while a
/// connect still waits for it. That is a dropped connection, not a failed connect: with
/// the kill switch on it is held and brought back, also when it happens in a restart,
/// where a failed connect would give the system proxy back.
#[cfg(windows)]
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real processes"]
async fn a_core_that_ends_during_the_wait_is_held_by_the_kill_switch() {
    let cores_cache = cache_dir();
    if cores::installed_version(&cores_cache, CoreKind::Mihomo).is_none() || !cores_cache.join("geosite.dat").exists() {
        ensure_cores().await;
    }
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for file in [cores::binary_name(CoreKind::Mihomo), "geoip.dat", "geosite.dat"] {
        std::fs::copy(cores_cache.join(file), engine.paths.cores_dir().join(file)).unwrap();
    }
    let mut s = engine.settings();
    s.system_proxy = false;
    s.kill_switch = true;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    engine.update_settings(s.clone()).await.unwrap();
    let port = s.core.mixed_port;
    let plain = format!("proxies:
  - {{name: S, type: socks5, server: 127.0.0.1, port: {}}}
proxy-groups:
  - {{name: Sel, type: select, proxies: [S]}}
rules:
  - MATCH,Sel
", socks_server().await);
    let never = format!("{plain}rule-providers:
  late: {{type: http, behavior: domain, url: 'http://127.0.0.1:{}/list', interval: 0}}
", list_server(None).await);
    engine.add_profile(&plain, Some("Plain".into())).await.unwrap();
    let late = engine.add_profile(&never, Some("Never".into())).await.unwrap();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));

    // Another profile starts the core over, and the connect waits for the new one.
    engine.set_ready_wait(Duration::from_secs(60));
    let restarting = tokio::spawn({
        let engine = engine.clone();
        async move { engine.set_active_profile(&late.id).await }
    });
    let until = async |what: &str, done: &dyn Fn() -> bool| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "{what}: {:?}", engine.status());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    until("no restart", &|| engine.status().busy && !engine.status().running).await;
    until("the new core did not open the proxy port", &|| std::net::TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_millis(500)).is_ok()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(engine.status().busy && !engine.status().running, "{:?}", engine.status());

    // Stop only the Mihomo this test started (the machine may be running Kova for real).
    let dir = root.path().file_name().unwrap().to_string_lossy().to_string();
    let filter = format!("Name='mihomo.exe' AND ParentProcessId={} AND CommandLine LIKE '%{dir}%'", std::process::id());
    let script = format!("Get-CimInstance Win32_Process -Filter \"{filter}\" | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}");
    let _ = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output();

    restarting.await.unwrap().unwrap_or_else(|e| panic!("the restart failed, which leaves nothing for the kill switch to hold: {e}"));
    until("the drop went unnoticed", &|| !engine.status().running).await;
    engine.set_ready_wait(Duration::from_secs(2));
    until("the kill switch did not bring it back", &|| engine.status().running).await;
    engine.stop().await.unwrap();
    assert!(!engine.status().running);
}

/// Counts the connections made to the server on `port`, which it passes on to it.
async fn counted(port: u16) -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let front = l.local_addr().unwrap().port();
    let count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let seen = count.clone();
    tokio::spawn(async move {
        while let Ok((mut inbound, _)) = l.accept().await {
            seen.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            tokio::spawn(async move {
                let Ok(mut out) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else { return };
                let _ = tokio::io::copy_bidirectional(&mut inbound, &mut out).await;
            });
        }
    });
    (front, count)
}

/// After shared core setup, run the first imported endpoint over numeric loopback only.
/// Additional endpoints are checked with -t only, never used for traffic.
async fn check_tcp_link(
    mut listener: serde_json::Value,
    tls_domain: Option<&str>,
    link: impl FnOnce(u16) -> String,
    check_import: impl FnOnce(&[serde_json::Value]),
) {
    use serde_json::json;
    use std::sync::atomic::Ordering;

    let cache = ensure_cores().await;
    let version = cores::installed_version(&cache, CoreKind::Mihomo).expect("need cached Mihomo in target/test-cores");
    assert_eq!(version.trim_start_matches('v'), cores::pinned_tag(CoreKind::Mihomo).trim_start_matches('v'));
    let mihomo = cores::binary_path(&cache, CoreKind::Mihomo);
    let command = |dir: &std::path::Path, config: serde_json::Value| {
        let file = dir.join("config.yaml");
        std::fs::write(&file, config.to_string()).unwrap();
        let mut cmd = tokio::process::Command::new(&mihomo);
        cmd.current_dir(dir).arg("-d").arg(dir).arg("-f").arg(file).kill_on_drop(true);
        cmd
    };
    let tcp_port = || std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let target = target_server().await;
    let route = |via: &str| format!("AND,((NETWORK,TCP),(IP-CIDR,127.0.0.1/32,no-resolve),(DST-PORT,{target})),{via}");
    let server_dir = tempfile::tempdir().unwrap();
    let certificate = tls_domain.map(|domain| {
        let cert = std::process::Command::new(cores::binary_path(&cache, CoreKind::Xray))
            .current_dir(server_dir.path())
            .args(["tls", "cert", &format!("-domain={domain}"), "-json"])
            .output().unwrap();
        assert!(cert.status.success(), "Xray failed to generate the listener certificate");
        let cert: serde_json::Value = serde_json::from_slice(&cert.stdout).unwrap();
        let pem = |k: &str| cert[k].as_array().unwrap().iter().map(|l| l.as_str().unwrap()).collect::<Vec<_>>().join("\n") + "\n";
        let certificate = pem("certificate");
        listener["certificate"] = certificate.clone().into();
        listener["private-key"] = pem("key").into();
        certificate
    });
    let port = tcp_port();
    listener["listen"] = "127.0.0.1".into();
    listener["port"] = port.into();
    let mut server = command(server_dir.path(), json!({
        "mode": "rule",
        "listeners": [listener],
        "rules": [route("DIRECT"), "MATCH,REJECT"]
    })).spawn().unwrap();
    listening(&mut server, &[port]).await;

    // Only the imported TCP outbound knows the relay port. Readiness probes go
    // straight to the listeners so a direct HTTP request cannot satisfy the count.
    let (relay, connections) = counted(port).await;
    let parsed = kova_core::subscription::parse(&link(relay)).unwrap();
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let proxies: Vec<_> = parsed.nodes.iter().map(kova_core::clash::to_clash).collect();
    check_import(&proxies);
    let tcp = &proxies[0];
    assert_eq!(tcp["server"], "127.0.0.1");
    assert_eq!(tcp["port"], relay);

    let client_dir = tempfile::tempdir().unwrap();
    if proxies.len() > 1 {
        let result = command(client_dir.path(), json!({ "proxies": proxies })).arg("-t").output().await.unwrap();
        assert!(result.status.success(), "{}{}", String::from_utf8_lossy(&result.stdout), String::from_utf8_lossy(&result.stderr));
    }
    let proxy = tcp_port();
    let mut config = json!({
        "mode": "rule",
        "listeners": [{ "name": "local-http", "type": "http", "listen": "127.0.0.1", "port": proxy }],
        "proxies": [tcp],
        "rules": [route(&parsed.nodes[0].name), "MATCH,REJECT"]
    });
    // Trust only this run's listener in the temporary client. The spelling is Mihomo's.
    if let Some(cert) = &certificate {
        config["tls"] = json!({ "custom-certifactes": [cert] });
    }
    let mut client = command(client_dir.path(), config);
    if certificate.is_some() {
        client.env("DISABLE_SYSTEM_CA", "true").env("DISABLE_EMBED_CA", "true");
    }
    let mut client = client.spawn().unwrap();
    listening(&mut client, &[proxy]).await;
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    let http = reqwest::Client::builder()
        .no_proxy()
        .proxy(reqwest::Proxy::http(format!("http://127.0.0.1:{proxy}")).unwrap())
        .timeout(Duration::from_secs(10))
        .build().unwrap();
    let response = http.get(format!("http://127.0.0.1:{target}/")).send().await.unwrap().error_for_status().unwrap();
    assert_eq!(response.text().await.unwrap(), "hello from target");
    assert!(connections.load(Ordering::SeqCst) > 0, "HTTP bypassed the {} listener", tcp["type"]);
    client.kill().await.unwrap();
    server.kill().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads missing cores and runs pinned Mihomo"]
async fn mierus_link_carries_http_over_tcp() {
    let password = uuid::Uuid::new_v4().simple();
    let listener = serde_json::json!({
        "name": "local-mieru", "type": "mieru",
        "transport": "TCP", "users": { "kova": format!("test@{password}") }
    });
    let link = |relay| format!(
        "mierus://k%6Fva:test%40{password}@127.0.0.1?profile=Example&port={relay}&port=8000-8010&protocol=TCP&protocol=UDP&mtu=1400"
    );
    check_tcp_link(listener, None, link, |proxies| {
        let [tcp, udp] = proxies else { panic!("expected both Mieru endpoints") };
        for endpoint in proxies {
            assert_eq!(endpoint["type"], "mieru");
            assert_eq!(endpoint["server"], "127.0.0.1");
            assert_eq!(endpoint["username"], "kova");
            assert_eq!(endpoint["password"], format!("test@{password}"));
            assert_eq!(endpoint["udp"], true);
        }
        assert_eq!(tcp["transport"], "TCP");
        assert!(tcp.get("port-range").is_none());
        assert_eq!(udp["transport"], "UDP");
        assert_eq!(udp["port-range"], "8000-8010");
        assert!(udp.get("port").is_none());
    }).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads missing cores and runs pinned Mihomo"]
async fn sudoku_link_carries_http_over_tcp() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::json;

    let key = uuid::Uuid::new_v4().simple().to_string();
    let listener = json!({
        "name": "local-sudoku", "type": "sudoku", "key": key,
        "table-type": "prefer_ascii", "aead-method": "chacha20-poly1305",
        "padding-min": 5, "padding-max": 15,
        "enable-pure-downlink": true, "disable-http-mask": true
    });
    let link = |relay| {
        let payload = json!({
            "n": "Sudoku", "h": "127.0.0.1", "p": relay, "k": key,
            "a": "ascii", "e": "chacha20-poly1305", "hd": true
        });
        format!("sudoku://{}", URL_SAFE_NO_PAD.encode(payload.to_string()))
    };
    check_tcp_link(listener, None, link, |proxies| {
        let [tcp] = proxies else { panic!("expected one Sudoku endpoint") };
        assert_eq!(tcp["name"], "Sudoku");
        assert_eq!(tcp["type"], "sudoku");
        assert_eq!(tcp["key"], key);
        assert_eq!(tcp["udp"], true);
        assert_eq!(tcp["table-type"], "prefer_ascii");
        assert_eq!(tcp["aead-method"], "chacha20-poly1305");
        assert_eq!(tcp["padding-min"], 5);
        assert_eq!(tcp["padding-max"], 15);
        assert_eq!(tcp["enable-pure-downlink"], true);
        assert_eq!(tcp["http-mask"], false);
    }).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads missing cores and runs pinned Xray and Mihomo"]
async fn trusttunnel_link_carries_http_over_tcp() {
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use serde_json::json;

    let password = uuid::Uuid::new_v4().simple().to_string();
    let listener = json!({
        "name": "local-trusttunnel", "type": "trusttunnel", "network": ["tcp"],
        "users": [{ "username": "kova", "password": password }]
    });
    let link = |relay| {
        let mut payload = Vec::new();
        // All tags and lengths in this fixture fit in one-byte QUIC varints.
        let mut field = |tag: u8, value: &[u8]| {
            assert!(tag < 64 && value.len() < 64);
            payload.extend([tag, value.len() as u8]);
            payload.extend_from_slice(value);
        };
        field(0, &[1]); // version
        field(1, b"localhost");
        field(2, format!("127.0.0.1:{relay}").as_bytes());
        field(3, b"cover.example");
        field(5, b"kova");
        field(6, password.as_bytes());
        field(9, &[1]); // HTTP/2
        field(12, b"Fixture");
        format!("tt://?{}", URL_SAFE_NO_PAD.encode(payload))
    };
    check_tcp_link(listener, Some("localhost"), link, |proxies| {
        let [tcp] = proxies else { panic!("expected one TrustTunnel endpoint") };
        assert_eq!(tcp["name"], "Fixture");
        assert_eq!(tcp["type"], "trusttunnel");
        assert_eq!(tcp["username"], "kova");
        assert_eq!(tcp["password"], password);
        assert_eq!(tcp["sni"], "cover.example");
        assert_eq!(tcp["name-cert-verify"], "localhost");
        assert_eq!(tcp["quic"], false);
        assert_eq!(tcp["udp"], true);
        assert!(matches!(tcp.get("skip-cert-verify"), None | Some(serde_json::Value::Bool(false))));
    }).await;
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads missing cores and runs pinned Xray and Mihomo"]
async fn masque_link_carries_http_over_tcp() {
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use kova_core::model::Protocol;
    use serde_json::{Value, json};
    use std::sync::atomic::Ordering;

    let cache = ensure_cores().await;
    let version = cores::installed_version(&cache, CoreKind::Xray).expect("need cached Xray in target/test-cores");
    assert_eq!(version.trim_start_matches('v'), cores::pinned_tag(CoreKind::Xray).trim_start_matches('v'));
    let xray = cores::binary_path(&cache, CoreKind::Xray);
    let dir = tempfile::tempdir().unwrap();
    let cert = std::process::Command::new(&xray)
        .current_dir(dir.path())
        .args(["tls", "cert", "-domain=localhost", "-json"])
        .output().unwrap();
    assert!(cert.status.success(), "Xray failed to generate the listener certificate");
    let cert: Value = serde_json::from_slice(&cert.stdout).unwrap();

    // TEST-NET-1 exists only inside CONNECT-IP. Both cores reject unmatched traffic
    // by default, and the server's only permitted dial is the loopback redirect.
    let destination = "192.0.2.1";
    let target = target_server().await;
    let run = |file: &str, inbound: Value, outbound: Value| {
        let config = json!({
            "log": { "loglevel": "info" },
            "inbounds": [inbound],
            "outbounds": [{ "protocol": "blackhole", "tag": "reject" }, outbound],
            "routing": { "domainStrategy": "AsIs", "rules": [{
                "network": "tcp", "ip": [destination], "port": target.to_string(),
                "outboundTag": outbound["tag"]
            }] }
        });
        std::fs::write(dir.path().join(file), config.to_string()).unwrap();
        tokio::process::Command::new(&xray)
            .current_dir(dir.path())
            .args(["run", "-c", file])
            .kill_on_drop(true)
            .spawn().unwrap()
    };
    let port = free_port();
    let password = format!("~!{}", uuid::Uuid::new_v4().simple());
    let mut server = run("server.json", json!({
        "listen": "127.0.0.1", "port": port, "protocol": "masque",
        "settings": { "users": [{ "email": "kova", "pass": password }], "address": ["10.14.0.1/24"] },
        "streamSettings": {
            "network": "masque", "security": "tls", "masqueSettings": {},
            "tlsSettings": { "alpn": ["h2"], "certificates": [{ "certificate": cert["certificate"], "key": cert["key"] }] }
        }
    }), json!({
        "protocol": "freedom", "tag": "target",
        "settings": { "redirect": format!("127.0.0.1:{target}"), "finalRules": [{ "action": "allow" }] }
    }));
    listening(&mut server, &[port]).await;

    // Only the imported link uses the counted relay. The '~' in the credentials
    // gives the Basic token a literal '+' that must survive query decoding.
    let (relay, connections) = counted(port).await;
    let token = STANDARD.encode(format!("kova:{password}"));
    let link = format!(
        "masque://127.0.0.1:{relay}/?type=masque&security=tls&alpn=h2&sni=localhost&host=localhost\
         &headers=%7B%22Authorization%22%3A%22Basic%20{token}%22%7D#Fixture"
    );
    let parsed = kova_core::subscription::parse(&link).unwrap();
    assert!(parsed.warnings.is_empty(), "{:?}", parsed.warnings);
    let [node] = parsed.nodes.as_slice() else { panic!("expected one MASQUE endpoint") };
    assert_eq!(node.name, "Fixture");
    assert!(matches!(&node.protocol, Protocol::XrayOutbound { kind, .. } if kind == "masque"));
    let mut outbound = kova_core::gen_xray::outbound(node).expect("MASQUE outbound");
    assert_eq!(outbound["tag"], "Fixture");
    assert_eq!(outbound["protocol"], "masque");
    assert_eq!(outbound["settings"]["address"], "127.0.0.1");
    assert_eq!(outbound["settings"]["port"], relay);
    let stream = &mut outbound["streamSettings"];
    assert_eq!(stream["network"], "masque");
    assert_eq!(stream["security"], "tls");
    assert_eq!(stream["masqueSettings"]["host"], "localhost");
    assert_eq!(stream["masqueSettings"]["headers"], json!({ "Authorization": format!("Basic {token}") }));
    assert!(stream["masqueSettings"].get("warp").is_none());
    let tls = &mut stream["tlsSettings"];
    assert_eq!(tls["serverName"], "localhost");
    assert_eq!(tls["alpn"], json!(["h2"]));
    assert!(matches!(tls.get("allowInsecure"), None | Some(Value::Bool(false))));
    tls["disableSystemRoot"] = true.into();
    tls["certificates"] = json!([{ "usage": "verify", "certificate": cert["certificate"] }]);

    let proxy = free_port();
    let mut client = run("client.json", json!({
        "listen": "127.0.0.1", "port": proxy, "protocol": "http", "settings": {}
    }), outbound);
    listening(&mut client, &[proxy]).await;
    assert_eq!(connections.load(Ordering::SeqCst), 0);
    let response = tokio::time::timeout(Duration::from_secs(10), async {
        let mut socket = tunnel(proxy, destination, target).await;
        let request = format!("GET / HTTP/1.1\r\nHost: {destination}:{target}\r\nConnection: close\r\n\r\n");
        socket.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        socket.read_to_string(&mut response).await.unwrap();
        response
    }).await.expect("HTTP over MASQUE timed out");
    assert!(response.starts_with("HTTP/1.1 200 OK\r\n") && response.ends_with("\r\n\r\nhello from target"), "{response:?}");
    assert!(connections.load(Ordering::SeqCst) > 0, "HTTP bypassed the MASQUE listener");
    client.kill().await.unwrap();
    server.kill().await.unwrap();
}

/// Disconnecting with "keep direct connections alive": the core stays in Direct mode for
/// the connections that already went direct, also through a group, the proxied ones end at
/// once, nothing contacts the server any more (health checks, the profile's own listener,
/// tunnel and resolvers included), and the core stops when the direct ones do. Stopping or
/// connecting meanwhile starts clean.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real processes"]
async fn direct_connections_survive_a_disconnect() {
    let cores_cache = cache_dir();
    if cores::installed_version(&cores_cache, CoreKind::Mihomo).is_none() || !cores_cache.join("geosite.dat").exists() {
        ensure_cores().await;
    }
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for file in [cores::binary_name(CoreKind::Mihomo), "geoip.dat", "geosite.dat"] {
        std::fs::copy(cores_cache.join(file), engine.paths.cores_dir().join(file)).unwrap();
    }
    let (server, contacts) = counted(socks_server().await).await;
    let contacts = move || contacts.load(std::sync::atomic::Ordering::SeqCst);
    // `game` is routed through a group that is set to DIRECT.
    let (echo, game) = (echo_server().await, echo_server().await);
    let (base, pages) = pages_server().await;
    let (own_listener, own_tunnel, dns) = (free_port(), free_port(), free_port());
    pages.lock().unwrap().insert("/sub", format!("proxies:
  - {{name: S, type: socks5, server: 127.0.0.1, port: {server}}}
proxy-groups:
  - {{name: Proxy, type: select, proxies: [S]}}
  - {{name: Games, type: select, proxies: [DIRECT, S]}}
  - {{name: Checked, type: url-test, proxies: [S], url: '{base}/check', interval: 1, lazy: false}}
  - {{name: Outer, type: fallback, proxies: [Checked, Middle], url: '{base}/check', interval: 1, lazy: false}}
  - {{name: Middle, type: load-balance, proxies: [Checked], use: [Mine], url: '{base}/check', interval: 1, lazy: false}}
  - {{name: Last, type: url-test, proxies: [Outer, Middle, Games], use: [Mine], url: '{base}/check', interval: 1, lazy: false}}
proxy-providers:
  Mine: {{type: http, url: '{base}/p', interval: 3600, health-check: {{enable: true, url: '{base}/check', interval: 1, lazy: false}}}}
listeners:
  - {{name: via, type: mixed, port: {own_listener}, proxy: S}}
tunnels:
  - tcp,127.0.0.1:{own_tunnel},127.0.0.1:{echo},Proxy
dns:
  enable: true
  listen: 127.0.0.1:{dns}
  default-nameserver: ['127.0.0.1:1']
  nameserver: ['tcp://127.0.0.1:1#Proxy']
  nameserver-policy: {{'rule-set:list': 'tcp://127.0.0.1:1#Games'}}
rule-providers:
  list: {{type: inline, behavior: domain, payload: [list.invalid]}}
rules:
  - DST-PORT,{game},Games
  - DOMAIN,localhost,Proxy
  - MATCH,DIRECT
"));
    // Kova downloads the provider's list itself; the core reads it from a file.
    pages.lock().unwrap().insert("/p", format!("proxies:\n  - {{name: P, type: socks5, server: 127.0.0.1, port: {server}}}\n"));
    let mut s = engine.settings();
    s.system_proxy = false;
    s.keep_direct = true;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    engine.update_settings(s.clone()).await.unwrap();
    engine.add_profile(&format!("{base}/sub"), Some("drain".into())).await.unwrap();
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
    let port = s.core.mixed_port;

    let mut direct = tunnel(port, "127.0.0.1", echo).await;
    let mut grouped = tunnel(port, "127.0.0.1", game).await;
    let mut proxied = tunnel(port, "localhost", echo).await;
    let mut listened = tunnel(own_listener, "127.0.0.1", echo).await;
    let mut tunnelled = tokio::net::TcpStream::connect(("127.0.0.1", own_tunnel)).await.unwrap();
    assert!(alive(&mut direct).await && alive(&mut grouped).await && alive(&mut proxied).await);
    assert!(alive(&mut listened).await && alive(&mut tunnelled).await);
    let chains = engine.mihomo().await.unwrap().connections().await.unwrap().connections.into_iter().map(|c| c.chains).collect::<Vec<_>>();
    assert!(chains.contains(&vec!["Games".to_string(), "DIRECT".to_string()]), "{chains:?}");
    // The url-test group checks its server every second.
    let before = contacts();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert!(contacts() > before, "no health checks to stop");

    engine.disconnect().await.unwrap();
    let st = engine.status();
    assert!(!st.running && st.core.is_none() && st.draining == Some(2), "{st:?}");
    assert!(engine.proxy_url().is_none());
    assert!(alive(&mut direct).await, "the direct connection was cut");
    assert!(alive(&mut grouped).await, "the direct connection through a removed group was cut");
    for (what, s) in [("the server", &mut proxied), ("the profile's listener", &mut listened), ("the profile's tunnel", &mut tunnelled)] {
        assert!(!alive(s).await, "a connection through {what} survived the disconnect");
    }
    // A check under way may still arrive; then nothing more does, whatever the nesting.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let after = contacts();
    // What connects now goes direct too (Direct mode), also by the profile's own listener
    // and tunnel, which stay, and doesn't extend the wait.
    let mut later = tunnel(port, "localhost", echo).await;
    assert!(alive(&mut later).await);
    assert!(alive(&mut tunnel(own_listener, "127.0.0.1", echo).await).await, "the profile's listener is gone");
    assert!(alive(&mut tokio::net::TcpStream::connect(("127.0.0.1", own_tunnel)).await.unwrap()).await, "the profile's tunnel is gone");
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", dns)).await.is_ok(), "DNS no longer listens");
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(engine.status().draining, Some(2));
    assert_eq!(contacts(), after, "the server was contacted after the disconnect");
    assert!(alive(&mut direct).await && alive(&mut grouped).await);

    // The direct connections end: the core stops, although the later one is open.
    drop(grouped);
    drop(direct);
    let mut waited = 0;
    while engine.status().draining.is_some() {
        tokio::time::sleep(Duration::from_millis(250)).await;
        waited += 1;
        assert!(waited < 80, "the core stays: {:?}", engine.status());
    }
    assert!(!alive(&mut later).await);
    assert!(tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_err(), "the core still listens");

    // Connecting while it stays stops the old core first and connects normally.
    engine.start().await.unwrap_or_else(|e| panic!("start failed: {e}"));
    let mut direct = tunnel(port, "127.0.0.1", echo).await;
    assert!(alive(&mut direct).await);
    engine.disconnect().await.unwrap();
    assert_eq!(engine.status().draining, Some(1));
    engine.start().await.unwrap_or_else(|e| panic!("start during the wait failed: {e}"));
    assert!(engine.status().running && engine.status().draining.is_none());
    assert!(!alive(&mut direct).await);
    assert!(alive(&mut tunnel(port, "localhost", echo).await).await, "the new connection works through the server");

    // "Disconnect now".
    let mut direct = tunnel(port, "127.0.0.1", echo).await;
    assert!(alive(&mut direct).await);
    engine.disconnect().await.unwrap();
    assert_eq!(engine.status().draining, Some(1));
    engine.disconnect().await.unwrap();
    assert!(engine.status().draining.is_none());
    assert!(!alive(&mut direct).await);
}

/// Names and passwords that Go's YAML reader takes for something else when they are not
/// quoted must reach Mihomo as strings, in every kind of config Kova writes for it.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads cores and runs real processes"]
async fn mihomo_accepts_tricky_strings() {
    use kova_core::gen_mihomo;
    // Not taken for granted: on a fresh checkout the other tests may not be done fetching it.
    let mihomo = cores::binary_path(&ensure_cores().await, CoreKind::Mihomo);

    let long = "x".repeat(2000);
    let tricky = [
        "2001-12-14", "2001-12-14T21:59:43Z", "<<", "null", "Null", "~", "true", "FALSE", "yes", "off", "1_000",
        "a\u{1}b", "a\u{7f}b", "a\u{85}b", "a\u{2028}b", long.as_str(),
    ];
    let servers: Vec<serde_json::Value> = tricky
        .iter()
        .map(|s| serde_json::json!({ "name": s, "type": "trojan", "server": "127.0.0.1", "port": 1, "password": s }))
        .collect();
    let opts = kova_core::RuntimeOptions { secret: "0123456789abcdef".into(), presets: Vec::new(), without_geodata: true, ..Default::default() };

    let nodes: Vec<_> = servers.iter().map(|p| kova_core::clash::from_clash(p).unwrap()).collect();
    let plan = kova_core::compat::plan(&nodes, kova_core::CorePreference::Auto);
    let from_nodes = gen_mihomo::from_nodes(&nodes, &plan, &Default::default(), &opts);

    // An imported profile that also names providers this way.
    let providers = ["2001-12-14".to_string(), "1_000".to_string(), "a\u{1}b".to_string(), long.clone()];
    let rule_providers: serde_json::Map<_, _> = providers
        .iter()
        .map(|n| (n.clone(), serde_json::json!({ "type": "inline", "behavior": "domain", "payload": ["kova.invalid"] })))
        .collect();
    let proxy_providers: serde_json::Map<_, _> = providers
        .iter()
        .enumerate()
        .map(|(i, n)| {
            let server = serde_json::json!({ "name": format!("provided {i}"), "type": "trojan", "server": "127.0.0.1", "port": 1, "password": n });
            (n.clone(), serde_json::json!({ "type": "inline", "payload": [server] }))
        })
        .collect();
    let mut rules: Vec<String> = providers.iter().map(|n| format!("RULE-SET,{n},DIRECT")).collect();
    rules.push("MATCH,Sel".into());
    let profile = serde_json::json!({
        "proxies": servers,
        "proxy-providers": proxy_providers,
        "proxy-groups": [{ "name": "Sel", "type": "select", "proxies": tricky, "use": providers }],
        "rule-providers": rule_providers,
        "rules": rules,
    });
    let merged = gen_mihomo::merge_clash(&serde_yaml_ng::to_string(&profile).unwrap(), &opts).unwrap();

    let service = |config: &str| gen_mihomo::move_controller(&gen_mihomo::sanitize_for_service(config).unwrap(), free_port(), "2001-12-14").unwrap().0;
    let (from_nodes_moved, merged_moved) = (service(&from_nodes), service(&merged));

    let dir = tempfile::tempdir().unwrap();
    for (what, config) in [("from_nodes", from_nodes), ("merge_clash", merged), ("from_nodes for the service", from_nodes_moved), ("merge_clash for the service", merged_moved)] {
        let doc: serde_yaml_ng::Value = serde_yaml_ng::from_str(&config).unwrap();
        let written = doc["proxies"].as_sequence().unwrap();
        for s in tricky {
            assert!(written.iter().any(|p| p["name"].as_str() == Some(s) && p["password"].as_str() == Some(s)), "{what}: {s:?} is not in the config");
        }
        let file = dir.path().join("config.yaml");
        std::fs::write(&file, config).unwrap();
        let out = std::process::Command::new(&mihomo).arg("-t").arg("-d").arg(dir.path()).arg("-f").arg(&file).output().unwrap();
        assert!(out.status.success(), "{what}: {}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    }
}

/// A DNS server for the test's own names, so that none is looked up elsewhere: those
/// under `kova-far.org` get an address of the documentation range, so that no rule on a
/// local address takes them once resolved, all others this computer's.
async fn dns_server() -> u16 {
    let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let port = s.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut buf = [0u8; 512];
        loop {
            // Windows reports an answer nobody waited for as a failed receive.
            let Ok((n, from)) = s.recv_from(&mut buf).await else { continue };
            // The header, then the name as labels with their lengths, the type, the class.
            let (mut at, mut name) = (12, String::new());
            while at < n && buf[at] != 0 {
                let end = (at + 1 + buf[at] as usize).min(n);
                name.push_str(&String::from_utf8_lossy(&buf[at + 1..end]).to_ascii_lowercase());
                name.push('.');
                at = end;
            }
            if at + 5 > n {
                continue;
            }
            let a = buf[at + 1..at + 3] == [0, 1];
            let mut reply = buf[..at + 5].to_vec();
            reply[2..4].copy_from_slice(&[0x81, 0x80]);
            reply[6..12].copy_from_slice(&[0, u8::from(a), 0, 0, 0, 0]);
            if a {
                reply.extend_from_slice(&[0xc0, 12, 0, 1, 0, 1, 0, 0, 0, 60, 0, 4]);
                reply.extend_from_slice(if name.ends_with("kova-far.org.") { &[192, 0, 2, 77] } else { &[127, 0, 0, 1] });
            }
            let _ = s.send_to(&reply, from).await;
        }
    });
    port
}

/// A SOCKS5 server that takes every destination, whatever its name, to this computer.
async fn local_socks_server() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut head = [0u8; 2];
                s.read_exact(&mut head).await.ok()?;
                let mut methods = vec![0u8; head[1] as usize];
                s.read_exact(&mut methods).await.ok()?;
                s.write_all(&[5, 0]).await.ok()?;
                let mut request = [0u8; 4];
                s.read_exact(&mut request).await.ok()?;
                let len = match request[3] {
                    1 => 4,
                    4 => 16,
                    3 => s.read_u8().await.ok()? as usize,
                    _ => return None,
                };
                s.read_exact(&mut vec![0u8; len]).await.ok()?;
                let to = s.read_u16().await.ok()?;
                let mut out = tokio::net::TcpStream::connect(("127.0.0.1", to)).await.ok()?;
                s.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await.ok()?;
                tokio::io::copy_bidirectional(&mut s, &mut out).await.ok()
            });
        }
    });
    port
}

/// An echo server that counts what it is sent.
async fn counting_echo() -> (u16, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let received = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let count = received.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let count = count.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                while let Ok(n @ 1..) = s.read(&mut buf).await {
                    count.fetch_add(n, std::sync::atomic::Ordering::SeqCst);
                    if s.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            });
        }
    });
    (port, received)
}

/// The lines Mihomo logs, as the user's log gets them.
type CoreLines = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

fn core_lines(engine: &Engine) -> CoreLines {
    let lines = CoreLines::default();
    let (kept, mut events) = (lines.clone(), engine.subscribe());
    tokio::spawn(async move {
        loop {
            match events.recv().await {
                Ok(kova_engine::Event::Log { source, message, .. }) if source == "mihomo" => kept.lock().unwrap().push(message),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                _ => {}
            }
        }
    });
    lines
}

/// Whether `line` is about a connection from `source` on this computer.
fn from_port(line: &str, source: u16) -> bool {
    line.contains(&format!(" 127.0.0.1:{source}(")) || line.contains(&format!(" 127.0.0.1:{source} "))
}

/// What Mihomo reports about a real connection to `to`: one a program makes through the
/// proxy port and sends data into.
struct Real {
    rule: String,
    /// From the controller, the rule's target first; `None` when it isn't listed.
    chain: Option<Vec<String>>,
    failed: bool,
    source: u16,
}

async fn really_routed(ctl: &Controller, proxy: u16, to: &str, lines: &CoreLines) -> Real {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let source = socket.local_addr().unwrap().port();
    let mut s = socket.connect(std::net::SocketAddr::from(([127, 0, 0, 1], proxy))).await.unwrap();
    s.write_all(format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n\r\nping").as_bytes()).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(12);
    let line = loop {
        let found = lines.lock().unwrap().iter().find(|l| from_port(l, source) && l.contains(&format!("--> {to} "))).cloned();
        if let Some(line) = found {
            break line;
        }
        assert!(tokio::time::Instant::now() < deadline, "Mihomo logged nothing about {to}: {:#?}", lines.lock().unwrap());
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let failed = line.starts_with("[TCP] dial ");
    let logged = if failed {
        let (rule, _) = line.split_once(" (match ").unwrap().1.split_once(&format!(") 127.0.0.1:{source}")).unwrap();
        let (kind, payload) = rule.split_once('/').unwrap();
        if payload.is_empty() { kind.to_string() } else { format!("{kind}({payload})") }
    } else {
        line.split_once(" match ").unwrap().1.rsplit_once(" using ").unwrap().0.to_string()
    };
    // The controller's own account of the connection, while it is open; a rejected one
    // is closed at once.
    let mut chain = None;
    if !failed && !line.ends_with("REJECT") && !line.ends_with("REJECT]") {
        let open = ctl.get("/connections").await;
        let c = open["connections"].as_array().unwrap().iter().find(|c| c["metadata"]["sourcePort"] == source.to_string().as_str()).unwrap_or_else(|| panic!("{to} is not listed"));
        let (kind, payload) = (c["rule"].as_str().unwrap(), c["rulePayload"].as_str().unwrap());
        assert_eq!(logged, if payload.is_empty() { kind.to_string() } else { format!("{kind}({payload})") }, "the controller and the log disagree about {to}");
        chain = Some(c["chains"].as_array().unwrap().iter().rev().map(|x| x.as_str().unwrap().to_string()).collect());
    }
    Real { rule: logged, chain, failed, source }
}

/// One question and what is expected of it.
struct Case {
    input: String,
    /// The destination as Mihomo writes it.
    to: String,
    rule: &'static str,
    owner: Owner,
    way: Way,
    /// Nothing listens there.
    failed: bool,
}

fn case(input: impl Into<String>, to: impl Into<String>, rule: &'static str, owner: Owner, way: Way) -> Case {
    Case { input: input.into(), to: to.into(), rule, owner, way, failed: false }
}

impl Case {
    fn unreachable(self) -> Self {
        Self { failed: true, ..self }
    }
}

/// Everything the look-up tests share.
struct Asking {
    engine: std::sync::Arc<Engine>,
    root: PathBuf,
    proxy: u16,
    lines: CoreLines,
    received: std::sync::Arc<std::sync::atomic::AtomicUsize>,
    /// The destinations asked about, and the ports of the real connections.
    asked: Vec<String>,
    real: Vec<u16>,
}

impl Asking {
    /// Each answer is what is expected, and what Mihomo reports for a real connection.
    async fn check(&mut self, cases: &[Case]) {
        use std::sync::atomic::Ordering::SeqCst;
        let ctl = Controller::read(&self.root);
        for c in cases {
            let sent = self.received.load(SeqCst);
            let began = std::time::Instant::now();
            let answer = self.engine.route_of(&c.input).await.unwrap_or_else(|e| panic!("{}: {e}", c.input));
            eprintln!("{:<40} {:?} {answer:?}", c.input, began.elapsed());
            let RouteAnswer::Address { host, port, rule: Some(taken), way, chain, failure, .. } = answer else { panic!("{}: {answer:?}", c.input) };
            assert_eq!(kova_core::lookup::authority(&host, port), c.to, "{}", c.input);
            assert_eq!(taken.rule, c.rule, "{}", c.input);
            assert_eq!(taken.owner, Some(c.owner), "{}", c.input);
            assert_eq!(way, c.way, "{}: {chain:?}", c.input);
            assert_eq!(failure.is_some(), c.failed, "{}: {failure:?}", c.input);
            assert_eq!(taken.learned.is_some(), c.owner == Owner::Learned, "{}", c.input);
            // The connection is closed as soon as the answer is known, with nothing sent.
            let mut left = true;
            for _ in 0..40 {
                let open = ctl.get("/connections").await;
                left = open["connections"].as_array().is_some_and(|l| l.iter().any(|x| x["metadata"]["destinationPort"] == port.to_string().as_str() && !self.real.contains(&x["metadata"]["sourcePort"].as_str().unwrap().parse().unwrap())));
                if !left {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            assert!(!left, "{}: Kova's connection stays open", c.input);
            assert_eq!(self.received.load(SeqCst), sent, "{}: something was sent to the destination", c.input);
            let real = really_routed(&ctl, self.proxy, &c.to, &self.lines).await;
            self.real.push(real.source);
            self.asked.push(c.to.clone());
            assert_eq!(taken.rule, real.rule, "{}: not the rule of a real connection", c.input);
            assert_eq!(failure.is_some(), real.failed, "{}", c.input);
            if let Some(real) = real.chain {
                assert_eq!(chain, real, "{}", c.input);
            }
            // A real connection's echo arrives before the next question is counted.
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    async fn program(&self, name: &str) -> Option<kova_engine::Naming> {
        match self.engine.route_of(name).await.unwrap() {
            RouteAnswer::Program { name: asked, rule } => {
                assert_eq!(asked, name);
                eprintln!("{name:<40} {rule:?}");
                rule
            }
            other => panic!("{name}: {other:?}"),
        }
    }
}

/// "Where does this go?" against the real Mihomo: for domains and addresses under the
/// user's rules, presets, learned sites, Kova's own rules and a Clash profile's, the
/// answer is the rule Mihomo reports for a real connection. Kova's own connections stay
/// out of the log, send nothing, and teach smart routing nothing. Everything stays on
/// this computer.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real processes"]
async fn the_route_look_up_answers_as_mihomo_routes() {
    let cores_cache = cache_dir();
    if cores::installed_version(&cores_cache, CoreKind::Mihomo).is_none() || !cores_cache.join("geosite.dat").exists() {
        ensure_cores().await;
    }
    let root = tempfile::tempdir().unwrap();
    // Sites learned earlier: a name and a bare address.
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    let learned = serde_json::json!([
        { "domain": "learned.kova-far.org", "route": "proxy", "reason": "reset", "learned_at": now },
        { "domain": "127.0.0.9", "route": "direct", "reason": "refused", "learned_at": now },
    ]);
    std::fs::write(root.path().join("learned.json"), learned.to_string()).unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let (echo, received) = counting_echo().await;
    let (socks, dns, web) = (local_socks_server().await, dns_server().await, target_server().await);
    let dead = free_port();
    let rule = |kind, value: &str, target: &str| Rule::new(kind, value, target);

    // Never the real system proxy, nor a port that may be somebody's: every port is the
    // test's own. Names are looked up, and groups tested, on this computer only.
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port_pair();
    s.core.test_url = format!("http://127.0.0.1:{web}/");
    s.core.dns.nameservers = vec![format!("127.0.0.1:{dns}")];
    s.core.dns.direct_nameservers = vec![format!("127.0.0.1:{dns}")];
    s.core.dns.override_profile = true;
    s.core.smart_routing = true;
    s.core.torrent = Some(TorrentRoute::Block);
    s.core.presets = vec![Preset::BlockAds, Preset::DirectIr];
    s.core.custom_rules = vec![
        rule(RuleKind::Domain, "exact.kova-lookup.test", "REJECT"),
        rule(RuleKind::DomainSuffix, "suffix.kova-lookup.test", PROXY),
        rule(RuleKind::DomainKeyword, "kovakeyword", "REJECT"),
        rule(RuleKind::DomainSuffix, "пример.test", "REJECT"),
        rule(RuleKind::IpCidr, "127.0.0.2/32", "REJECT"),
        rule(RuleKind::IpCidr, "127.0.0.3/32", PROXY),
        rule(RuleKind::IpCidr, "::1/128", "DIRECT"),
        rule(RuleKind::ProcessName, "steam.exe", "DIRECT"),
    ];
    engine.update_settings(s.clone()).await.unwrap();
    assert_eq!(engine.status().mixed_port, s.core.mixed_port);
    assert_eq!(engine.route_of("exact.kova-lookup.test").await.unwrap(), RouteAnswer::NotConnected);

    let links = engine.add_profile(&format!("socks://127.0.0.1:{socks}#Local\n"), Some("Look-up".into())).await.unwrap();
    let lines = core_lines(&engine);
    let mut events = engine.subscribe();
    start_or_explain(&engine, &mut events).await;
    engine.select(PROXY, "Local").await.unwrap();
    let mut asking = Asking { engine: engine.clone(), root: root.path().into(), proxy: s.core.mixed_port, lines, received, asked: Vec::new(), real: Vec::new() };
    // The learned lists are loaded just after the connect.
    let ctl = Controller::read(root.path());
    for list in ["kova-learned-proxy", "kova-learned-direct-ip"] {
        for _ in 0..50 {
            if ctl.rule_count(list).await == 2 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(ctl.rule_count(list).await, 2, "{list} not loaded");
    }

    use Owner::{Builtin, Learned, Profile, User};
    let ads = Owner::Preset { preset: Preset::BlockAds };
    let iran = Owner::Preset { preset: Preset::DirectIr };
    let at = |host: &str| format!("{host}:{echo}");
    let closed = |host: &str| format!("{host}:{dead}");
    asking
        .check(&[
            case("exact.kova-lookup.test", "exact.kova-lookup.test:443", "Domain(exact.kova-lookup.test)", User, Way::Reject),
            case(format!("  EXACT.Kova-Lookup.TEST.:{echo} "), at("exact.kova-lookup.test"), "Domain(exact.kova-lookup.test)", User, Way::Reject),
            case(at("a.suffix.kova-lookup.test"), at("a.suffix.kova-lookup.test"), "DomainSuffix(suffix.kova-lookup.test)", User, Way::Proxy),
            case(at("my-kovakeyword.test"), at("my-kovakeyword.test"), "DomainKeyword(kovakeyword)", User, Way::Reject),
            case(at("www.пример.test"), at("www.xn--e1afmkfd.test"), "OR(((DomainSuffix,пример.test) || (DomainSuffix,xn--e1afmkfd.test)))", User, Way::Reject),
            case("127.0.0.2", "127.0.0.2:443", "IPCIDR(127.0.0.2/32)", User, Way::Reject),
            case(at("127.0.0.3"), at("127.0.0.3"), "IPCIDR(127.0.0.3/32)", User, Way::Proxy),
            case(closed("[::1]"), closed("[::1]"), "IPCIDR(::1/128)", User, Way::Direct).unreachable(),
            case(at("doubleclick.net"), at("doubleclick.net"), "GeoSite(category-ads-all)", ads, Way::Reject),
            case(at("site.kova-lookup.ir"), at("site.kova-lookup.ir"), "DomainSuffix(ir)", iran, Way::Direct),
            case(closed("gone.kova-lookup.ir"), closed("gone.kova-lookup.ir"), "DomainSuffix(ir)", iran, Way::Direct).unreachable(),
            case(at("learned.kova-far.org"), at("learned.kova-far.org"), "RuleSet(kova-learned-proxy)", Learned, Way::Proxy),
            case(at("127.0.0.9"), at("127.0.0.9"), "RuleSet(kova-learned-direct-ip)", Learned, Way::Direct).unreachable(),
            case(at("127.0.0.1"), at("127.0.0.1"), "IPCIDR(127.0.0.0/8)", Builtin, Way::Direct),
            case(closed("127.0.0.1"), closed("127.0.0.1"), "IPCIDR(127.0.0.0/8)", Builtin, Way::Direct).unreachable(),
            case(at("printer.kova-lookup.lan"), at("printer.kova-lookup.lan"), "GeoSite(private)", Builtin, Way::Direct),
            case(at("other.kova-far.org"), at("other.kova-far.org"), "Match", Builtin, Way::Proxy),
        ])
        .await;
    let n = asking.program("Steam.exe").await.expect("the user's rule");
    assert_eq!((n.rule.as_str(), n.owner, n.conditional, n.way), ("ProcessName(steam.exe)", User, false, Some(Way::Direct)));
    let n = asking.program("qbittorrent.exe").await.expect("the torrent clients' rule");
    assert_eq!((n.owner, n.way), (Owner::Torrent, Some(Way::Reject)));
    assert_eq!(asking.program("nothing.exe").await, None);

    // A Clash profile, with the user's rules and presets applied to it. Its own rules
    // include one that reads like one of Kova's.
    let (base, pages) = pages_server().await;
    let clash = format!(
        "proxies:\n  - {{name: Local, type: socks5, server: 127.0.0.1, port: {socks}}}\n\
         proxy-groups:\n  - {{name: Pick, type: select, proxies: [Local, DIRECT]}}\n  - {{name: Blocker, type: select, proxies: [REJECT, DIRECT]}}\n\
         rule-providers:\n  names: {{type: inline, behavior: domain, payload: ['+.listed.test']}}\n  nets: {{type: inline, behavior: ipcidr, payload: ['127.0.0.6/32']}}\n\
         rules:\n  - DOMAIN-SUFFIX,clash.kova-lookup.test,Blocker\n  - RULE-SET,names,Pick\n  - RULE-SET,nets,REJECT,no-resolve\n\
         \x20 - AND,((DOMAIN-KEYWORD,logical),(NETWORK,TCP)),REJECT\n  - AND,((PROCESS-NAME,both.exe),(NETWORK,UDP)),REJECT\n\
         \x20 - PROCESS-NAME,gamez.exe,DIRECT\n  - PROCESS-PATH,/opt/games/pathed.exe,Pick\n\
         \x20 - GEOIP,PRIVATE,DIRECT,no-resolve\n  - GEOSITE,private,DIRECT\n  - MATCH,Pick\n"
    );
    pages.lock().unwrap().insert("/sub", clash);
    // Learned sites go ahead of the profile's own rules, which would take them.
    s = engine.settings();
    s.core.smart_profile_rules = true;
    engine.update_settings(s.clone()).await.unwrap();
    let profile = engine.add_profile(&format!("{base}/sub"), Some("Clash".into())).await.unwrap();
    engine.set_active_profile(&profile.id).await.unwrap();
    assert!(engine.status().running, "{:?}", engine.status());
    asking.root = root.path().into();
    let ctl = Controller::read(root.path());
    for _ in 0..50 {
        if ctl.rule_count("kova-learned-proxy").await == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    asking
        .check(&[
            case(at("a.clash.kova-lookup.test"), at("a.clash.kova-lookup.test"), "DomainSuffix(clash.kova-lookup.test)", Profile, Way::Reject),
            case(at("one.listed.test"), at("one.listed.test"), "RuleSet(names)", Profile, Way::Proxy),
            case(at("127.0.0.6"), at("127.0.0.6"), "RuleSet(nets)", Profile, Way::Reject),
            case(at("a.logical.test"), at("a.logical.test"), "AND(((DomainKeyword,logical) && (Network,tcp)))", Profile, Way::Reject),
            case(at("127.0.0.7"), at("127.0.0.7"), "GeoIP(private)", Profile, Way::Direct).unreachable(),
            case(at("a.suffix.kova-lookup.test"), at("a.suffix.kova-lookup.test"), "DomainSuffix(suffix.kova-lookup.test)", User, Way::Proxy),
            case(at("site.kova-lookup.ir"), at("site.kova-lookup.ir"), "DomainSuffix(ir)", iran, Way::Direct),
            case(at("learned.kova-far.org"), at("learned.kova-far.org"), "RuleSet(kova-learned-proxy)", Learned, Way::Proxy),
            // A preset's address rule has looked the name up by then.
            case(at("printer.kova-lookup.lan"), at("printer.kova-lookup.lan"), "GeoIP(private)", Profile, Way::Direct),
        ])
        .await;
    let n = asking.program("steam.exe").await.expect("the user's rule");
    assert_eq!(n.owner, User);
    let n = asking.program("gamez.exe").await.expect("the profile's rule");
    assert_eq!((n.rule.as_str(), n.owner, n.conditional, n.way), ("ProcessName(gamez.exe)", Profile, false, Some(Way::Direct)));
    let n = asking.program("pathed.exe").await.expect("the rule on its path");
    assert_eq!((n.rule.as_str(), n.chain), ("ProcessPath(/opt/games/pathed.exe)", vec!["Pick".to_string(), "Local".to_string()]));
    let n = asking.program("both.exe").await.expect("the rule with two conditions");
    assert_eq!((n.owner, n.conditional, n.way), (Profile, true, Some(Way::Reject)));

    // The group's choice is where the traffic goes now.
    engine.select("Pick", "DIRECT").await.unwrap();
    asking.check(&[case(at("one.listed.test"), at("one.listed.test"), "RuleSet(names)", Profile, Way::Direct)]).await;
    engine.select("Pick", "Local").await.unwrap();

    // Not applied to Clash profiles: the profile's rules alone, loaded without a restart.
    s = engine.settings();
    s.core.apply_rules_to_clash_profiles = false;
    engine.update_settings(s.clone()).await.unwrap();
    asking
        .check(&[
            // Without the user's rule the profile's own list of local names takes it.
            case(at("a.suffix.kova-lookup.test"), at("a.suffix.kova-lookup.test"), "GeoSite(private)", Profile, Way::Direct),
            case(at("other.kova-far.org"), at("other.kova-far.org"), "Match", Profile, Way::Proxy),
        ])
        .await;
    assert_eq!(asking.program("steam.exe").await, None);

    // The log level doesn't matter to the question.
    s.core.log_level = kova_core::options::LogLevel::Silent;
    engine.update_settings(s.clone()).await.unwrap();
    let answer = engine.route_of(&at("a.clash.kova-lookup.test")).await.unwrap();
    assert!(matches!(&answer, RouteAnswer::Address { rule: Some(t), way: Way::Reject, .. } if t.owner == Some(Profile)), "{answer:?}");
    s.core.log_level = kova_core::options::LogLevel::Info;

    for mode in [Mode::Global, Mode::Direct] {
        s.core.mode = mode;
        engine.update_settings(s.clone()).await.unwrap();
        for input in ["other.kova-far.org", "steam.exe"] {
            assert_eq!(engine.route_of(input).await.unwrap(), RouteAnswer::Mode { mode }, "{input}");
        }
    }
    s.core.mode = Mode::Rule;
    engine.update_settings(s.clone()).await.unwrap();

    // Xray in front can't be asked.
    engine.stop().await.unwrap();
    // Xray reads no port in a resolver's address; nothing is looked up here.
    s.core.dns.nameservers = vec!["127.0.0.1".into()];
    s.core.dns.direct_nameservers = s.core.dns.nameservers.clone();
    engine.update_settings(s.clone()).await.unwrap();
    engine.set_active_profile(&links.id).await.unwrap();
    engine.edit_profile(&links.id, kova_engine::engine::ProfilePatch { core: Some(kova_core::CorePreference::Xray), ..Default::default() }).await.unwrap();
    start_or_explain(&engine, &mut events).await;
    assert_eq!(engine.status().core, Some(CoreKind::Xray), "{:?}", engine.status());
    assert_eq!(engine.route_of("other.kova-far.org").await.unwrap(), RouteAnswer::Xray);

    // None of Kova's own connections reached the user's log: every line about a
    // destination asked about is about a real connection. Waited out first, Mihomo's
    // retries of what it couldn't open.
    tokio::time::sleep(Duration::from_secs(6)).await;
    let lines = asking.lines.lock().unwrap().clone();
    for to in &asking.asked {
        for line in lines.iter().filter(|l| l.contains(&format!("--> {to} "))) {
            assert!(asking.real.iter().any(|source| from_port(line, *source)), "a question reached the log: {line}");
        }
    }
    assert!(!lines.iter().any(|l| l.contains(&at("a.clash.kova-lookup.test")) && !asking.real.iter().any(|source| from_port(l, *source))));
    assert_eq!(engine.learned_sites().len(), 2, "{:?}", engine.learned_sites());
    assert!(engine.smart_suggestions().is_empty(), "{:?}", engine.smart_suggestions());
    assert!(asking.asked.len() >= 20, "{}", asking.asked.len());

    engine.stop().await.unwrap();
    assert_eq!(engine.route_of("other.kova-far.org").await.unwrap(), RouteAnswer::NotConnected);
}

/// The user's rules as the running Mihomo counts them, in the order they were saved.
async fn hits_of(engine: &Engine) -> Vec<Option<u64>> {
    match engine.rule_hits().await.unwrap() {
        RuleHits::Counts { rules } => rules.into_iter().map(|r| r.hits).collect(),
        other => panic!("{other:?}"),
    }
}

/// [`hits_of`] once it says `want`; Mihomo counts a connection as it takes it.
async fn hits_become(engine: &Engine, want: &[Option<u64>]) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    loop {
        let now = hits_of(engine).await;
        if now == want || tokio::time::Instant::now() > deadline {
            assert_eq!(now, want);
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Rule hit counts and the switch of a rule against the real Mihomo: a rule's count rises
/// with the connections it takes and starts again after a reconnect or a change of rules,
/// a rule that is switched off is not followed (its traffic falls to the next rule) and
/// stays off after a reconnect and after the engine is made again from the same folder.
/// Everything stays on this computer, on ports of the test's own.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real processes"]
async fn rule_hits_count_and_a_rule_switched_off_is_not_followed() {
    let cores_cache = cache_dir();
    if cores::installed_version(&cores_cache, CoreKind::Mihomo).is_none() || !cores_cache.join("geosite.dat").exists() {
        ensure_cores().await;
    }
    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for entry in std::fs::read_dir(&cores_cache).unwrap() {
        let e = entry.unwrap();
        if e.path().is_file() {
            std::fs::copy(e.path(), engine.paths.cores_dir().join(e.file_name())).unwrap();
        }
    }
    let (echo, socks, dns, web) = (echo_server().await, local_socks_server().await, dns_server().await, target_server().await);
    let rule = |kind, value: &str, target: &str| Rule::new(kind, value, target);

    // Never the real system proxy, nor a port that may be somebody's.
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port_pair();
    s.core.test_url = format!("http://127.0.0.1:{web}/");
    s.core.dns.nameservers = vec![format!("127.0.0.1:{dns}")];
    s.core.dns.direct_nameservers = vec![format!("127.0.0.1:{dns}")];
    s.core.dns.override_profile = true;
    s.core.presets.clear();
    // `localhost` goes through the server (which is this computer), 127.0.0.1 is blocked,
    // and the last never takes anything. Without the second, 127.0.0.1 would go direct by
    // Kova's rule for the local network.
    s.core.custom_rules = vec![rule(RuleKind::Domain, "localhost", PROXY), rule(RuleKind::IpCidr, "::ffff:127.0.0.1/128", "REJECT"), rule(RuleKind::DomainSuffix, "kova-never.test", "DIRECT")];
    engine.update_settings(s.clone()).await.unwrap();
    assert_eq!(engine.rule_hits().await.unwrap(), RuleHits::NotConnected);
    engine.add_profile(&format!("socks://127.0.0.1:{socks}#Local\n"), Some("Hits".into())).await.unwrap();
    let mut events = engine.subscribe();
    start_or_explain(&engine, &mut events).await;
    assert_eq!(engine.status().mixed_port, s.core.mixed_port);
    let port = s.core.mixed_port;
    applied_live(&mut events);

    // None has taken anything yet.
    hits_become(&engine, &[Some(0), Some(0), Some(0)]).await;
    // Each connection counts for the rule that took it, and for no rule after it.
    for _ in 0..2 {
        assert!(!alive(&mut tunnel(port, "127.0.0.1", echo).await).await, "the rule does not block");
    }
    assert!(alive(&mut tunnel(port, "localhost", echo).await).await, "no way through the server");
    hits_become(&engine, &[Some(1), Some(2), Some(0)]).await;

    // A reconnect starts the count again.
    engine.stop().await.unwrap();
    assert_eq!(engine.rule_hits().await.unwrap(), RuleHits::NotConnected);
    start_or_explain(&engine, &mut events).await;
    hits_become(&engine, &[Some(0), Some(0), Some(0)]).await;
    assert!(!alive(&mut tunnel(port, "127.0.0.1", echo).await).await);
    hits_become(&engine, &[Some(0), Some(1), Some(0)]).await;

    // Switched off, the rule is loaded out of the running core without a reconnect: its
    // connections fall to the next rule (here Kova's own, which sends the local network
    // direct), nothing counts for it, and the others' counts start again.
    s.core.custom_rules[1].disabled = true;
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events), "the switch was not loaded live: {:?}", engine.status());
    hits_become(&engine, &[Some(0), None, Some(0)]).await;
    assert!(alive(&mut tunnel(port, "127.0.0.1", echo).await).await, "a rule that is off is still followed");
    assert!(alive(&mut tunnel(port, "localhost", echo).await).await);
    hits_become(&engine, &[Some(1), None, Some(0)]).await;

    // It stays off after a reconnect...
    engine.stop().await.unwrap();
    start_or_explain(&engine, &mut events).await;
    assert!(alive(&mut tunnel(port, "127.0.0.1", echo).await).await, "a rule that is off came back with a reconnect");
    hits_become(&engine, &[Some(0), None, Some(0)]).await;

    // ...and after Kova is started again from the same folder.
    engine.stop().await.unwrap();
    drop(engine);
    let engine = Engine::new(root.path()).unwrap();
    assert!(engine.settings().core.custom_rules[1].disabled);
    assert_eq!(engine.settings().core.mixed_port, port);
    let mut events = engine.subscribe();
    start_or_explain(&engine, &mut events).await;
    assert!(alive(&mut tunnel(port, "127.0.0.1", echo).await).await, "a rule that is off came back with a restart");
    hits_become(&engine, &[Some(0), None, Some(0)]).await;

    // Switched on again it blocks, and counts.
    let mut s = engine.settings();
    s.core.custom_rules[1].disabled = false;
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events), "the switch was not loaded live: {:?}", engine.status());
    assert!(!alive(&mut tunnel(port, "127.0.0.1", echo).await).await);
    hits_become(&engine, &[Some(0), Some(1), Some(0)]).await;

    // Each spelling of an IDNA rule takes the same position, target and hit count.
    // Send raw SOCKS domain bytes so a client library cannot convert the test inputs.
    s.core.custom_rules.extend([
        rule(RuleKind::Domain, "пример.рф", "REJECT"),
        rule(RuleKind::DomainSuffix, "пример.test", "REJECT"),
        rule(RuleKind::DomainSuffix, "test", "DIRECT"),
    ]);
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events));
    for host in ["пример.рф", "xn--e1afmkfd.xn--p1ai", "sub.пример.test", "sub.xn--e1afmkfd.test"] {
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
            socket.write_all(&[5, 1, 0]).await.unwrap();
            let mut greeting = [0; 2];
            socket.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [5, 0]);

            let mut request = vec![5, 1, 0, 3, u8::try_from(host.len()).unwrap()];
            request.extend_from_slice(host.as_bytes());
            request.extend_from_slice(&echo.to_be_bytes());
            socket.write_all(&request).await.unwrap();
            let mut reply = [0; 2];
            let _ = socket.read_exact(&mut reply).await;
        }).await.unwrap_or_else(|_| panic!("SOCKS request for {host} stalled"));
    }
    hits_become(&engine, &[Some(0), Some(0), Some(0), Some(2), Some(2), Some(0)]).await;
    let host = format!("sub.пример.test:{echo}");
    let answer = engine.route_of(&host).await.unwrap();
    let expected_key = s.core.custom_rules[4].log_key();
    assert!(matches!(&answer, RouteAnswer::Address { rule: Some(t), way: Way::Reject, .. }
        if t.owner == Some(Owner::User) && t.rule == expected_key), "{answer:?}");

    // No rules are used in Global mode, and nothing is counted.
    s.core.mode = Mode::Global;
    engine.update_settings(s.clone()).await.unwrap();
    assert_eq!(engine.rule_hits().await.unwrap(), RuleHits::Mode { mode: Mode::Global });
    s.core.mode = Mode::Rule;
    engine.update_settings(s.clone()).await.unwrap();
    engine.stop().await.unwrap();
}

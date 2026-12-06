//! A changed config through the real pipe server, with a real Mihomo and real traffic:
//! the connection stays on the same core, open connections whose route stays survive, and
//! Mihomo's controller port is never free meanwhile. A private service instance on its
//! own pipe; the installed service is not touched.
//! Needs Mihomo and the routing data in `target/test-cores` (the kova-engine e2e test
//! puts them there).
//! Run with: `cargo test -p kova-service --test reload_e2e -- --ignored --nocapture`
#![cfg(windows)]

use std::path::PathBuf;
use std::time::Duration;

use kova_core::options::{Rule, RuleKind};
use kova_engine::Engine;
use kova_engine::service::{Request, call};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn test_cores() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/test-cores")
}

/// A port free for TCP and for UDP: Mihomo's proxy port needs both, and the system
/// hands out TCP ports whose UDP side is taken or reserved.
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

async fn echo_server() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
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

type Body = std::sync::Arc<std::sync::Mutex<String>>;

/// Answers every request with what `body` holds at the time.
async fn page(body: Body) -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            let mut buf = [0u8; 2048];
            let _ = s.read(&mut buf).await;
            let body = body.lock().unwrap().clone();
            let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
        }
    });
    port
}

async fn tunnel(proxy: u16, port: u16) -> TcpStream {
    let mut s = TcpStream::connect(("127.0.0.1", proxy)).await.unwrap();
    s.write_all(format!("CONNECT 127.0.0.1:{port} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes()).await.unwrap();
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

async fn alive(s: &mut TcpStream) -> bool {
    let ping = async {
        s.write_all(b"ping").await.ok()?;
        let mut back = [0u8; 4];
        s.read_exact(&mut back).await.ok()?;
        Some(&back == b"ping")
    };
    tokio::time::timeout(Duration::from_secs(3), ping).await.ok().flatten() == Some(true)
}

/// Who listens on `port` and since when, as Windows tells it.
fn listener_of(port: u16) -> String {
    let script = format!("Get-NetTCPConnection -State Listen -LocalPort {port} | ForEach-Object {{ \"$($_.LocalAddress) $($_.OwningProcess) $($_.CreationTime.Ticks)\" }}");
    let out = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// Tries over and over to take `port`, as another program would, until told to end;
/// how often it was tried and how often it worked.
fn try_to_take(port: u16) -> impl FnOnce() -> (u32, u32) {
    let done = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let end = done.clone();
    let thread = std::thread::spawn(move || {
        let (mut tries, mut taken) = (0, 0);
        while !end.load(std::sync::atomic::Ordering::SeqCst) {
            tries += 1;
            taken += u32::from(std::net::TcpListener::bind(("127.0.0.1", port)).is_ok());
        }
        (tries, taken)
    });
    move || {
        done.store(true, std::sync::atomic::Ordering::SeqCst);
        thread.join().unwrap()
    }
}

fn applied_live(events: &mut tokio::sync::broadcast::Receiver<kova_engine::Event>) -> bool {
    let mut applied = false;
    while let Ok(event) = events.try_recv() {
        if let kova_engine::Event::Log { source, message, .. } = event {
            if source == "kova" {
                eprintln!("kova: {message}");
            }
            applied |= message == "the change was applied without reconnecting";
        }
    }
    applied
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real cores; needs target/test-cores from the engine e2e test"]
async fn a_changed_config_is_loaded_by_the_service() {
    assert!(test_cores().join("mihomo.exe").exists(), "run the kova-engine e2e test first to download the cores");
    let home = tempfile::tempdir().unwrap();
    let svc_cores = home.path().join("cores");
    std::fs::create_dir_all(&svc_cores).unwrap();
    for f in ["mihomo.exe", "geoip.dat", "geosite.dat"] {
        std::fs::copy(test_cores().join(f), svc_cores.join(f)).unwrap();
    }
    // Current data of the default source: nothing is downloaded or refreshed.
    let now = kova_engine::store::now();
    std::fs::write(svc_cores.join("geodata.json"), format!(r#"{{"source":"default","verified":true,"updated_at":{now}}}"#)).unwrap();
    let pipe = format!(r"\\.\pipe\kova-reload-e2e-{}", std::process::id());
    // SAFETY: set before any other thread reads the environment.
    unsafe {
        std::env::set_var("KOVA_SERVICE_PIPE", &pipe);
        std::env::set_var("KOVA_FORCE_SERVICE", "1");
    }
    // A release build ignores the variable and would drive the installed service.
    assert_eq!(kova_engine::service::pipe_name(), pipe, "run these tests as a debug build");
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(kova_service::serve(pipe.clone(), home.path().to_path_buf(), async {
        let _ = stop_rx.await;
    }));
    for _ in 0..50 {
        if call(&Request::Hello, Duration::from_secs(2)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    for f in ["mihomo.exe", "geoip.dat", "geosite.dat"] {
        std::fs::copy(test_cores().join(f), engine.paths.cores_dir().join(f)).unwrap();
    }
    let mut events = engine.subscribe();
    // Connections to `game` have a rule of their own; those to `echo` only the catch-all.
    let (echo, game) = (echo_server().await, echo_server().await);

    // A subscription with a proxy provider, both on this computer.
    let list = Body::default();
    let provided = |name: &str| format!("proxies:\n  - {{name: {name}, type: socks5, server: 127.0.0.1, port: 1}}\n");
    *list.lock().unwrap() = provided("P1");
    let list_port = page(list.clone()).await;
    let config = Body::default();
    *config.lock().unwrap() = format!("proxy-providers:\n  Mine: {{type: http, url: 'http://127.0.0.1:{list_port}/p', interval: 3600}}\nproxy-groups:\n  - {{name: Sel, type: select, use: [Mine]}}\nrules:\n  - DST-PORT,{game},DIRECT\n  - MATCH,DIRECT\n");
    let config_port = page(config.clone()).await;

    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    engine.update_settings(s.clone()).await.unwrap();
    let profile = engine.add_profile(&format!("http://127.0.0.1:{config_port}/sub"), Some("svc".into())).await.unwrap();
    engine.start().await.unwrap_or_else(|e| panic!("start through the service failed: {e}"));
    assert!(engine.uses_service().await);
    let mut direct = tunnel(s.core.mixed_port, echo).await;
    let mut ruled = tunnel(s.core.mixed_port, game).await;
    assert!(alive(&mut direct).await && alive(&mut ruled).await);
    applied_live(&mut events);

    // The gate still lets no config through to the service's Mihomo.
    let api = engine.mihomo().await.unwrap();
    let refused = api.reload("mixed-port: 1\n").await.unwrap_err().to_string();
    assert!(refused.contains("does not pass this request"), "{refused}");
    assert!(alive(&mut direct).await);

    // Where the service's Mihomo really listens.
    let written = std::fs::read_to_string(home.path().join("run").join("config.yaml")).unwrap();
    let written: serde_yaml_ng::Value = serde_yaml_ng::from_str(&written).expect("valid service config");
    let controller: std::net::SocketAddr = written["external-controller"].as_str().expect("service controller address").parse().expect("valid service controller address");
    assert!(controller.ip().is_loopback(), "{controller}");
    let inner = controller.port();
    let before = listener_of(inner);
    assert!(before.starts_with("127.0.0.1 "), "{before}");
    // Windows tells a listener's age to the second.
    tokio::time::sleep(Duration::from_millis(1500)).await;

    // A rule change: the service loads it; what the catch-all routed ends, a connection
    // with a rule that stays does not.
    s.core.custom_rules = vec![Rule { kind: RuleKind::DomainSuffix, value: "blocked.example".into(), target: "REJECT".into(), disabled: false }];
    let probe = try_to_take(inner);
    engine.update_settings(s.clone()).await.unwrap();
    let (tries, taken) = probe();
    assert!(applied_live(&mut events), "not loaded live: {:?}", engine.status());
    assert!(engine.uses_service().await);
    // `PUT /configs?force=true` keeps the controller's listener.
    eprintln!("controller port during the reload: taken {taken} of {tries} tries; listener {before} then {}", listener_of(inner));
    assert!(tries > 0 && taken == 0, "the controller port was free");
    assert_eq!(listener_of(inner), before, "Mihomo listens anew after a reload");
    assert!(!alive(&mut direct).await, "a connection the catch-all routed stays");
    assert!(alive(&mut ruled).await, "a connection with its own rule was cut");
    // Kova's own requests to the controller still pass the gate.
    assert!(api.version().await.is_ok());

    // A new rule ahead of the connection's own takes it: it ends, and new ones follow.
    s.core.custom_rules = vec![Rule { kind: RuleKind::IpCidr, value: "127.0.0.1/32".into(), target: "REJECT".into(), disabled: false }];
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events), "not loaded live: {:?}", engine.status());
    assert!(!alive(&mut ruled).await, "the new rule does not end the connection it takes");
    assert!(!alive(&mut tunnel(s.core.mixed_port, game).await).await, "the new rule does not apply");

    s.core.custom_rules.clear();
    engine.update_settings(s.clone()).await.unwrap();
    assert!(applied_live(&mut events));
    let mut direct = tunnel(s.core.mixed_port, echo).await;
    assert!(alive(&mut direct).await);

    // A provider's changed list reaches the service's Mihomo with the config.
    *list.lock().unwrap() = provided("P2");
    engine.update_profile(&profile.id).await.unwrap();
    assert!(applied_live(&mut events), "not loaded live: {:?}", engine.status());
    let names: Vec<String> = engine.proxies().await.unwrap().proxies.into_keys().collect();
    assert!(names.iter().any(|n| n == "P2") && !names.iter().any(|n| n == "P1"), "{names:?}");
    assert!(alive(&mut direct).await, "the open connection was cut");
    let kept: Vec<_> = std::fs::read_dir(home.path().join("run").join("providers")).unwrap().flatten().collect();
    assert_eq!(kept.len(), 1);

    // Only the app that started Mihomo may change its config.
    let other = Request::Reload { config: "mixed-port: 1\n".into(), owner_pid: std::process::id() + 4, files: Vec::new() };
    let refused = call(&other, Duration::from_secs(10)).await.unwrap_err().to_string();
    assert!(refused.contains("only the app that started"), "{refused}");
    assert!(alive(&mut direct).await);

    // A disconnect that keeps direct connections takes the servers and groups out of the
    // service's Mihomo with the same request.
    let mut s = engine.settings();
    s.keep_direct = true;
    engine.update_settings(s).await.unwrap();
    engine.disconnect().await.unwrap();
    let st = engine.status();
    assert!(!st.running && st.draining.is_some(), "{st:?}");
    assert!(alive(&mut direct).await, "the direct connection was cut");
    let written = std::fs::read_to_string(home.path().join("run").join("config.yaml")).unwrap();
    assert!(written.contains("MATCH,DIRECT") && !written.contains("proxy-providers") && !written.contains("proxy-groups"), "{written}");
    assert!(std::fs::read_dir(home.path().join("run").join("providers")).map(|d| d.count()).unwrap_or(0) == 0, "a server list stays");
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert!(engine.status().draining.is_some() && alive(&mut direct).await);

    // After a disconnect there is nothing to load a config into.
    engine.stop().await.unwrap();
    assert!(std::net::TcpListener::bind(("127.0.0.1", inner)).is_ok(), "the probe above can tell a free port");
    let after = Request::Reload { config: "mixed-port: 1\n".into(), owner_pid: std::process::id(), files: Vec::new() };
    let refused = call(&after, Duration::from_secs(10)).await.unwrap_err().to_string();
    assert!(refused.contains("not running"), "{refused}");

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
}

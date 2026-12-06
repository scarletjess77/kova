//! The service path end to end, without registering a Windows service: the pipe server
//! runs in-process on a private pipe, and the engine is told to use it. TUN stays off,
//! so nothing on the machine is rerouted.
//!
//! Needs the cores the engine e2e test downloads into `target/test-cores`.
//! Run with: `cargo test -p kova-service --test service_e2e -- --ignored --nocapture`
#![cfg(windows)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::time::Duration;

use kova_core::options::{GeoSource, Mode, PROXY, Rule, RuleKind};
use kova_engine::Engine;
use kova_engine::service::{Request, call};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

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

/// Wait until the test server `server` accepts connections on `port`.
async fn listening(server: &mut tokio::process::Child, port: u16) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    // Bounded: Windows takes seconds to give up on a port nothing listens on.
    while !matches!(tokio::time::timeout(Duration::from_millis(500), tokio::net::TcpStream::connect(("127.0.0.1", port))).await, Ok(Ok(_))) {
        assert!(server.try_wait().unwrap().is_none(), "test server exited");
        assert!(tokio::time::Instant::now() < deadline, "the test server does not listen on port {port}");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(server.try_wait().unwrap().is_none(), "test server exited");
}

/// Fetch the target's page through the proxy. A failure shows the status and what Mihomo
/// in the service logged. Mihomo answers 502 with an empty body when it can't carry a
/// request: with a failed dial in its log, and with no word of the request when it was
/// not handling traffic yet.
async fn assert_served(engine: &Engine, client: &reqwest::Client, target: u16, what: &str) {
    let (status, body) = match client.get(format!("http://localhost:{target}/")).send().await {
        Ok(r) => (Some(r.status().as_u16()), r.text().await.map_err(|e| format!("{e:?}"))),
        Err(e) => (None, Err(format!("{e:?}"))),
    };
    if status == Some(200) && body.as_deref() == Ok("hello via service") {
        return;
    }
    // Mihomo's last lines may still be on their way to the service.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let log = match call(&Request::Logs { since: 0 }, Duration::from_secs(5)).await {
        Ok(r) => r.lines.into_iter().map(|(_, line)| line).collect::<Vec<_>>().join("\n"),
        Err(e) => format!("(not to be had: {e})"),
    };
    panic!("{what}: status {status:?}, body {body:?}\nengine: {:?}\nMihomo in the service logged:\n{log}", engine.status());
}

/// End the Mihomo this test's in-process service started, and no other: the machine may
/// be running Kova for real.
fn kill_service_core() {
    let filter = format!("Name='mihomo.exe' AND ParentProcessId={}", std::process::id());
    let script = format!("Get-CimInstance Win32_Process -Filter \"{filter}\" | ForEach-Object {{ Stop-Process -Id $_.ProcessId -Force }}");
    let _ = std::process::Command::new("powershell").args(["-NoProfile", "-Command", &script]).output();
}

async fn target_server() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let body = "hello via service";
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    port
}

/// The server of a rule list that takes `delay` over every answer, and whether the list
/// has been asked for.
async fn list_server(delay: Duration) -> (u16, Arc<AtomicBool>) {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let asked = Arc::new(AtomicBool::new(false));
    let asking = asked.clone();
    tokio::spawn(async move {
        while let Ok((mut s, _)) = l.accept().await {
            let asking = asking.clone();
            tokio::spawn(async move {
                let _ = s.read(&mut [0; 4096]).await;
                asking.store(true, SeqCst);
                tokio::time::sleep(delay).await;
                let body = "payload:\n  - '+.kova-e2e.invalid'\n";
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    (port, asked)
}

/// Passes the app's requests on to the service on the pipe `to`, from the pipe `name`.
/// While the flag it returns is set, a Status gets no answer: Kova has lost contact with a
/// service whose Mihomo runs on. The count it returns is of the Status requests so far.
fn relay(name: String, to: String) -> (Arc<AtomicBool>, Arc<AtomicUsize>) {
    use tokio::net::windows::named_pipe::ServerOptions;
    let deaf = Arc::new(AtomicBool::new(false));
    let unanswered = deaf.clone();
    let statuses = Arc::new(AtomicUsize::new(0));
    let counted = statuses.clone();
    let mut next = ServerOptions::new().first_pipe_instance(true).create(&name).unwrap();
    tokio::spawn(async move {
        loop {
            next.connect().await.unwrap();
            let app = std::mem::replace(&mut next, ServerOptions::new().create(&name).unwrap());
            let (to, unanswered, counted) = (to.clone(), unanswered.clone(), counted.clone());
            tokio::spawn(async move {
                let mut app = BufReader::new(app);
                let mut request = String::new();
                app.read_line(&mut request).await.ok()?;
                if request.contains(r#""op":"status""#) {
                    counted.fetch_add(1, SeqCst);
                    if unanswered.load(SeqCst) {
                        return None;
                    }
                }
                let service = loop {
                    match kova_engine::service::open_pipe(&to) {
                        Ok(open) => break open,
                        Err(_) => tokio::time::sleep(Duration::from_millis(20)).await,
                    }
                };
                let mut service = BufReader::new(service);
                service.write_all(request.as_bytes()).await.ok()?;
                let mut answer = String::new();
                service.read_line(&mut answer).await.ok()?;
                app.write_all(answer.as_bytes()).await.ok()?;
                // Until the app has read it and hung up.
                let _ = tokio::time::timeout(Duration::from_secs(5), app.read_line(&mut String::new())).await;
                Some(())
            });
        }
    });
    (deaf, statuses)
}

/// A server that answers every request with `body`, as a provider's address does.
async fn text_server(body: String) -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            let body = body.clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            });
        }
    });
    port
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "runs real cores; needs target/test-cores from the engine e2e test"]
async fn engine_runs_mihomo_through_the_service() {
    assert!(test_cores().join("mihomo.exe").exists(), "run the kova-engine e2e test first to download the cores");

    // A private service instance with Mihomo and geodata already in place (no downloads).
    let home = tempfile::tempdir().unwrap();
    let svc_cores = home.path().join("cores");
    std::fs::create_dir_all(&svc_cores).unwrap();
    for f in ["mihomo.exe", "geoip.dat", "geosite.dat"] {
        std::fs::copy(test_cores().join(f), svc_cores.join(f)).unwrap();
    }
    std::fs::write(svc_cores.join("geodata.json"), r#"{"source":"default","verified":true,"updated_at":0}"#).unwrap();
    let pipe = format!(r"\\.\pipe\kova-test-{}", std::process::id());
    // The app talks to the service by way of the test, which can then lose its answers.
    let front = format!("{pipe}-front");
    // SAFETY: set before any other thread reads the environment.
    unsafe {
        std::env::set_var("KOVA_SERVICE_PIPE", &front);
        std::env::set_var("KOVA_FORCE_SERVICE", "1");
    }
    // A release build ignores the variable and would drive the installed service.
    assert_eq!(kova_engine::service::pipe_name(), front, "run these tests as a debug build");
    let (deaf, statuses) = relay(front, pipe.clone());
    let (stop_tx, stop_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(kova_service::serve(pipe.clone(), home.path().to_path_buf(), async {
        let _ = stop_rx.await;
    }));
    // Wait until the service is listening.
    for _ in 0..50 {
        if call(&Request::Hello, Duration::from_secs(2)).await.is_ok() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    // Clients that connect and vanish, or connect and never write, must not stop it.
    {
        use tokio::net::windows::named_pipe::ClientOptions;
        for _ in 0..5 {
            drop(ClientOptions::new().open(&pipe).unwrap());
            tokio::time::sleep(Duration::from_millis(30)).await;
        }
        let _idle = loop {
            match ClientOptions::new().open(&pipe) {
                Ok(c) => break c,
                Err(_) => tokio::time::sleep(Duration::from_millis(30)).await,
            }
        };
        let hello = call(&Request::Hello, Duration::from_secs(5)).await.expect("service still answers with an idle client connected");
        assert!(hello.ok);
    }

    let hello = call(&Request::Hello, Duration::from_secs(5)).await.expect("service answers");
    eprintln!("service: {:?} core {:?}", hello.version, hello.core_version);
    assert!(hello.core_version.is_some());
    assert_eq!(hello.exe_sha256, kova_engine::service::own_exe_sha256(), "the service reports the hash of its executable");

    // An unsafe config is refused.
    let bad = call(&Request::Start { config: "external-controller: 0.0.0.0:9090\n".into(), geodata: GeoSource::Default, owner_pid: std::process::id(), files: Vec::new() }, Duration::from_secs(10)).await;
    assert!(bad.is_err(), "config without a secret on a public controller must be refused");

    // Local Xray server playing the remote end.
    let uuid = "b831381d-6324-4d53-ad4f-8cda48b30811";
    let ws_port = free_port();
    let srv_dir = tempfile::tempdir().unwrap();
    let srv_cfg = srv_dir.path().join("server.json");
    std::fs::write(&srv_cfg, serde_json::json!({
        // With this Xray also prints a line for every connection it accepts.
        "log": { "loglevel": "warning" },
        "inbounds": [{ "listen": "127.0.0.1", "port": ws_port, "protocol": "vless", "settings": { "clients": [{ "id": uuid }], "decryption": "none" },
                       "streamSettings": { "network": "ws", "wsSettings": { "path": "/ws" } } }],
        "outbounds": [{ "protocol": "freedom", "settings": { "finalRules": [{ "action": "allow" }] } }]
    }).to_string()).unwrap();
    let mut xray = tokio::process::Command::new(test_cores().join("xray.exe")).args(["run", "-c", srv_cfg.to_str().unwrap()]).kill_on_drop(true).spawn().unwrap();
    listening(&mut xray, ws_port).await;
    let target = target_server().await;

    let root = tempfile::tempdir().unwrap();
    let engine = Engine::new(root.path()).unwrap();
    // Current routing data in place: a connect without it downloads it, and starts the
    // core over in the middle of the test when only the proxy can reach it.
    for f in ["geoip.dat", "geosite.dat"] {
        std::fs::copy(test_cores().join(f), engine.paths.cores_dir().join(f)).unwrap();
    }
    let now = kova_engine::store::now();
    std::fs::write(engine.paths.cores_dir().join("geodata.json"), format!(r#"{{"source":"default","verified":true,"updated_at":{now}}}"#)).unwrap();
    let mut events = engine.subscribe();
    let mut s = engine.settings();
    s.system_proxy = false;
    s.core.mixed_port = free_port();
    s.core.presets.clear();
    s.core.custom_rules = vec![Rule { kind: RuleKind::Domain, value: "localhost".into(), target: PROXY.into(), disabled: false }];
    engine.update_settings(s.clone()).await.unwrap();
    engine.add_profile(&format!("vless://{uuid}@127.0.0.1:{ws_port}?encryption=none&security=none&type=ws&path=%2Fws#Svc WS"), None).await.unwrap();

    engine.start().await.unwrap_or_else(|e| panic!("start through the service failed: {e}"));
    assert!(engine.status().running);
    let client = reqwest::Client::builder().proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{}", s.core.mixed_port)).unwrap()).timeout(Duration::from_secs(15)).build().unwrap();
    assert_served(&engine, &client, target, "through the service").await;

    // Mihomo's log lines arrive through the service.
    let mut got_log = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !got_log {
        if let Ok(Ok(kova_engine::Event::Log { source, .. })) = tokio::time::timeout(Duration::from_millis(500), events.recv()).await {
            got_log = source == "mihomo";
        }
    }
    assert!(got_log, "no Mihomo log lines were relayed from the service");

    // A Clash profile whose servers come from a proxy provider. Kova downloads the
    // provider's list itself and points Mihomo at the file; the Mihomo in the service
    // has a folder of its own and must still find the servers.
    let provider = format!("proxies:\n  - {{name: Prov WS, type: vless, server: 127.0.0.1, port: {ws_port}, uuid: {uuid}, network: ws, tls: false, udp: true, ws-opts: {{path: /ws}}}}\n");
    let provider_port = text_server(provider).await;
    let with_provider = format!(
        "proxy-providers:\n  prov:\n    type: http\n    url: http://127.0.0.1:{provider_port}/prov.yaml\n    interval: 3600\nproxy-groups:\n  - {{name: Sel, type: select, use: [prov]}}\nrules:\n  - MATCH,Sel\n"
    );
    let p = engine.add_profile(&with_provider, Some("Providers".into())).await.unwrap();
    let switched = engine.set_active_profile(&p.id).await;
    assert!(switched.is_ok(), "a profile with a proxy provider did not start through the service: {switched:?} / {:?}", engine.status());
    let names: Vec<String> = engine.proxies().await.map(|s| s.proxies.into_keys().collect()).unwrap_or_default();
    assert!(names.iter().any(|n| n == "Prov WS"), "the provider's server is missing in the service's Mihomo; it lists {names:?}");
    assert_served(&engine, &client, target, "no connection through the provider's server").await;

    // Mihomo loads a rule list before it carries traffic: the connect through the service
    // waits for that too.
    let with_list = |list: u16| {
        format!(
            "{}rule-providers:\n  late: {{type: http, behavior: domain, url: 'http://127.0.0.1:{list}/list', interval: 0}}\n",
            with_provider.replace("  - MATCH,Sel\n", "  - RULE-SET,late,REJECT\n  - MATCH,Sel\n")
        )
    };
    let delay = Duration::from_secs(4);
    let p = engine.add_profile(&with_list(list_server(delay).await.0), Some("Late".into())).await.unwrap();
    let began = std::time::Instant::now();
    engine.set_active_profile(&p.id).await.unwrap_or_else(|e| panic!("the profile with a rule list did not start: {e} / {:?}", engine.status()));
    assert_served(&engine, &client, target, "connected before the rule list was loaded").await;
    assert!(began.elapsed() >= delay, "{:?}", began.elapsed());
    assert_eq!(engine.status().warning, None);

    let until = async |what: &str, done: &dyn Fn() -> bool| {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        while !done() {
            assert!(tokio::time::Instant::now() < deadline, "{what}: {:?}", engine.status());
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    // Switch to the profile `id`, which starts the core over.
    let switch = |id: String| {
        let engine = engine.clone();
        tokio::spawn(async move { engine.set_active_profile(&id).await })
    };
    // Until the new connect waits for its Mihomo. `asked` is of the new profile's rule
    // list, which only the new core asks for, once its ports are open. That can be before
    // the service has answered the Start, so Kova may not have looked yet; losing contact
    // then rightly fails the connect. Kova asks how the core is before each look at its
    // ports: by the third such request from here on it has seen them open.
    let waiting = async |asked: &AtomicBool| {
        until("the new core did not ask for its rule list", &|| asked.load(SeqCst)).await;
        let before = statuses.load(SeqCst);
        until("the connect did not go on looking after the new core", &|| statuses.load(SeqCst) >= before + 3).await;
        assert!(engine.status().busy && !engine.status().running, "{:?}", engine.status());
    };

    // Kova can lose contact with the service while its Mihomo runs on. That ends no wait,
    // and leaves out nothing a connect does: Global mode would stay on DIRECT. (A group of
    // a name of its own, which no choice Mihomo remembers can name.)
    let mut global = engine.settings();
    global.core.mode = Mode::Global;
    engine.update_settings(global).await.unwrap();
    let (list, asked) = list_server(delay).await;
    let unheard = with_list(list).replace("name: Sel,", "name: Unheard,").replace("MATCH,Sel", "MATCH,Unheard");
    let p = engine.add_profile(&unheard, Some("Unheard".into())).await.unwrap();
    let restarting = switch(p.id);
    waiting(&asked).await;
    deaf.store(true, SeqCst);
    let began = std::time::Instant::now();
    restarting.await.unwrap().unwrap_or_else(|e| panic!("lost contact failed the connect: {e}"));
    let waited = began.elapsed();
    deaf.store(false, SeqCst);
    assert!(engine.status().running, "{:?}", engine.status());
    let chosen = engine.proxies().await.unwrap().groups.into_iter().find(|g| g.name == "GLOBAL").unwrap().now;
    assert_eq!(chosen, "Unheard", "Global mode was left alone, after a wait of {waited:?}");
    assert!(waited >= Duration::from_secs(2), "lost contact ended the wait: {waited:?}");
    assert_served(&engine, &client, target, "after contact was lost").await;
    // The watchdog finds it running again.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(engine.status().running, "{:?}", engine.status());
    let mut by_rules = engine.settings();
    by_rules.core.mode = Mode::Rule;
    engine.update_settings(by_rules).await.unwrap();

    // A core that ends in the service while a connect waits for it is a dropped
    // connection too: the restart does not fail, and the kill switch brings it back.
    let mut held = engine.settings();
    held.kill_switch = true;
    engine.update_settings(held).await.unwrap();
    engine.set_ready_wait(Duration::from_secs(60));
    let (list, asked) = list_server(Duration::from_secs(600)).await;
    let p = engine.add_profile(&with_list(list), Some("Never".into())).await.unwrap();
    let restarting = switch(p.id);
    waiting(&asked).await;
    kill_service_core();
    restarting.await.unwrap().unwrap_or_else(|e| panic!("the restart failed, which leaves nothing for the kill switch to hold: {e}"));
    until("the drop went unnoticed", &|| !engine.status().running).await;
    engine.set_ready_wait(Duration::from_secs(2));
    until("the kill switch did not bring it back", &|| engine.status().running).await;
    let mut released = engine.settings();
    released.kill_switch = false;
    engine.update_settings(released).await.unwrap();

    // A crash inside the service is noticed by the app.
    kill_service_core();
    let mut noticed = false;
    for _ in 0..40 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if !engine.status().running && engine.status().error.is_some() {
            noticed = true;
            break;
        }
    }
    assert!(noticed, "core crash in the service went unnoticed: {:?}", engine.status());

    // The service stops Mihomo when the app that started it exits.
    let mut owner = std::process::Command::new("ping").args(["-n", "3", "127.0.0.1"]).stdout(std::process::Stdio::null()).spawn().unwrap();
    let ctl = free_port();
    let cfg = format!("mixed-port: {}\nexternal-controller: 127.0.0.1:{ctl}\nsecret: 0123456789abcdef0123456789abcdef\nrules:\n  - MATCH,DIRECT\n", free_port());
    call(&Request::Start { config: cfg, geodata: GeoSource::Default, owner_pid: owner.id(), files: Vec::new() }, Duration::from_secs(30)).await.unwrap();

    // Only the providers' lists may come with a config: any other file name is refused.
    let elsewhere = Request::Start { config: String::new(), geodata: GeoSource::Default, owner_pid: std::process::id(), files: vec![("providers/../config.yaml".into(), "x".into())] };
    let refused = call(&elsewhere, Duration::from_secs(10)).await.unwrap_err().to_string();
    assert!(refused.contains("does not keep a file"), "{refused}");
    assert!(call(&Request::Status, Duration::from_secs(5)).await.unwrap().running);
    let _ = owner.wait();
    let mut stopped = false;
    for _ in 0..20 {
        tokio::time::sleep(Duration::from_millis(250)).await;
        let st = call(&Request::Status, Duration::from_secs(5)).await.unwrap();
        if !st.running {
            eprintln!("stopped: {:?}", st.exit);
            stopped = true;
            break;
        }
    }
    assert!(stopped, "Mihomo kept running after its owner exited");

    let _ = stop_tx.send(());
    server.await.unwrap().unwrap();
    let _ = xray.kill().await;
}

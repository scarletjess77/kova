//! Periodic checks for the manually selected server. Only the controller can
//! test a candidate. The transfer goes through the run's dedicated listener.

use std::collections::HashMap;
use std::time::Duration;

use tokio::time::{Instant, timeout};

use kova_core::gen_mihomo::ANTI_DPI_PROXY;

use super::{Engine, Mihomo, Mode, ProxyGroup, ProxySnapshot, RuntimeOptions};

const CONTROLLER: Duration = Duration::from_secs(2);
const LATENCY: Duration = Duration::from_secs(6);
const BATCH: usize = 8;
const FULL_BATCH: usize = 2 * BATCH;
const RETRY_AFTER: Duration = Duration::from_secs(10 * 60);

#[derive(Clone)]
pub(super) struct Listeners {
    main: u16,
    global: Option<u16>,
    password: String,
}

impl Listeners {
    pub(super) fn allocate(opts: &mut RuntimeOptions, main_group: &str, chosen: &mut Vec<u16>) -> crate::Result<Self> {
        let main = listener_port(chosen)?;
        chosen.push(main);
        let global = if main_group == "GLOBAL" {
            None
        } else {
            let port = listener_port(chosen)?;
            chosen.push(port);
            Some(port)
        };
        opts.stall_port = Some(main);
        opts.stall_global_port = global;
        opts.stall_password = uuid::Uuid::new_v4().simple().to_string();
        Ok(Self { main, global, password: opts.stall_password.clone() })
    }
}

fn listener_port(chosen: &[u16]) -> crate::Result<u16> {
    for _ in 0..16 {
        let port = super::free_port()?;
        if !chosen.contains(&port) {
            super::port_available("127.0.0.1", port)?;
            return Ok(port);
        }
    }
    Err(crate::Error::Other("Could not find a free local port for transfer checks".into()))
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Generation {
    run: u64,
    stop: u64,
    revision: u64,
}

#[derive(Default)]
pub(super) struct History {
    generation: Option<Generation>,
    selector: String,
    selected: String,
    ping_failed: bool,
    transfer_failed: bool,
    // A server can keep answering HEAD even while downloads through it stall.
    avoid: HashMap<String, Instant>,
    cursor: usize,
}

impl History {
    fn observe(&mut self, generation: Generation, selector: &str, selected: &str, ping_failed: bool, transfer_failed: bool) -> (bool, bool) {
        if self.generation != Some(generation) || self.selector != selector || self.selected != selected {
            *self = Self { generation: Some(generation), selector: selector.to_owned(), selected: selected.to_owned(), ..Self::default() };
        }
        let dead = self.ping_failed && ping_failed;
        let stalled = self.transfer_failed && transfer_failed;
        self.ping_failed = ping_failed && !dead;
        self.transfer_failed = transfer_failed && !stalled;
        (dead, stalled)
    }

    fn candidates(&mut self, snap: &ProxySnapshot, group: &ProxyGroup, stalled: bool, limit: usize) -> Vec<String> {
        let mut names: Vec<_> = group.all.iter()
            .filter(|n| **n != group.now && server(snap, n))
            .cloned().collect();
        if stalled {
            self.avoid.retain(|_, until| *until > Instant::now());
            // Prefer a fresh alternative, but a recovered server may be the only way out.
            if names.iter().any(|name| !self.avoid.contains_key(name)) {
                names.retain(|name| !self.avoid.contains_key(name));
            }
        }
        if names.len() > limit {
            // Keep trying further into a long subscription if a whole batch fails.
            let count = names.len();
            names.rotate_left(self.cursor % count);
            self.cursor = (self.cursor + limit) % count;
            names.truncate(limit);
        }
        names
    }
}

fn server(snap: &ProxySnapshot, name: &str) -> bool {
    let Some(info) = snap.proxies.get(name) else { return false };
    name != ANTI_DPI_PROXY
        && !matches!(name.to_ascii_uppercase().as_str(), "" | "DIRECT" | "REJECT" | "REJECT-DROP" | "PASS" | "PASS-RULE" | "COMPATIBLE")
        && !snap.groups.iter().any(|g| g.name == name)
        && !matches!(info.kind.to_ascii_lowercase().as_str(),
            "" | "direct" | "reject" | "rejectdrop" | "pass" | "compatible" | "dns"
            | "selector" | "urltest" | "fallback" | "loadbalance" | "relay" | "smart")
}

fn manual<'a>(snap: &'a ProxySnapshot, main: &str, mode: Mode) -> Option<&'a ProxyGroup> {
    if mode == Mode::Direct || main.eq_ignore_ascii_case("DIRECT") {
        return None;
    }
    let selector = |name: &str| snap.groups.iter().find(|g| g.name == name && g.kind == "Selector" && g.all.contains(&g.now));
    // The dashboard can select a server in GLOBAL itself, or delegate to
    // the profile's main group. Never follow an arbitrary nested group.
    let group = if mode == Mode::Global {
        let global = selector("GLOBAL")?;
        if global.now == main { selector(main)? } else { global }
    } else {
        selector(main)?
    };
    server(snap, &group.now).then_some(group)
}

async fn fastest(api: &Mihomo, candidates: &[String], url: &str, split: bool) -> Option<String> {
    let width = if split { BATCH } else { FULL_BATCH };
    let mut best = None;
    for batch in candidates.chunks(width) {
        let tests = batch.iter().map(|name| async move {
            let delay = timeout(LATENCY, api.delay(name, url, 5000)).await.ok()?.ok()??;
            Some((name, delay))
        });
        for (name, delay) in futures_util::future::join_all(tests).await.into_iter().flatten() {
            if best.is_none_or(|(_, ms)| delay < ms) {
                best = Some((name, delay));
            }
        }
        if split && best.is_some() {
            break;
        }
    }
    best.map(|(name, _)| name.clone())
}

impl Engine {
    pub(super) fn invalidate_node_checks(&self) {
        self.node_revision.send_modify(|n| *n = n.wrapping_add(1));
    }

    /// Register the change before signalling cancellation so a new probe can't
    /// slip in between. Only the probe ever takes the exclusive side, and it
    /// never queues for it. In particular a mode patch holding 'run' cannot
    /// deadlock with a manual selection waiting for 'run'.
    pub(super) async fn changing_selection(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        let mut lock = std::pin::pin!(self.selecting.read());
        let polled = futures_util::poll!(lock.as_mut());
        self.invalidate_node_checks();
        match polled {
            std::task::Poll::Ready(guard) => guard,
            std::task::Poll::Pending => lock.await,
        }
    }

    /// The two options count failures independently. A replacement lasts
    /// only for this connection, like the mobile-data choice.
    pub async fn check_node(&self) -> Option<(String, String)> {
        // Only other checks use this mutex. Cancellation, a missing snapshot or a
        // skipped check must break the streak. No lifecycle lock spans the probes.
        let mut state = self.node_checks.try_lock().ok()?;
        let mut history = std::mem::take(&mut *state);
        let mut changed = self.node_revision.subscribe();
        let mut stopped = self.stops.subscribe();
        let _choice = self.selecting.try_write().ok()?;
        let (generation, api, main, mode, ping_url, listener) = {
            let run = self.run.try_lock().ok()?;
            let r = run.as_ref()?;
            let settings = self.settings.read().unwrap();
            let mode = settings.core.mode;
            if mode == Mode::Direct || mode != r.known.mode || self.is_kept_disconnected() {
                return None;
            }
            let ping_url = settings.auto_switch.then(|| settings.core.test_url().to_owned());
            let listener = r.stall.clone().filter(|_| settings.core.switch_on_stall);
            if ping_url.is_none() && listener.is_none() {
                return None;
            }
            let generation = Generation { run: r.id, stop: *stopped.borrow(), revision: *changed.borrow() };
            (generation, r.api.clone()?, r.main_group.clone(), mode, ping_url, listener)
        };
        let interrupted = api.interruptions();
        let current = || *self.node_revision.borrow() == generation.revision && self.stop_epoch() == generation.stop
            && !self.is_kept_disconnected() && api.interruptions() == interrupted;
        let sample = async {
            let snap = timeout(CONTROLLER, api.proxies()).await.ok()?.ok()?;
            let group = manual(&snap, &main, mode)?;
            if !current() {
                return None;
            }
            let ping = async {
                let url = ping_url.as_deref()?;
                timeout(LATENCY, api.delay(&group.now, url, 5000)).await.ok()?.ok()
            };
            let transfer = async {
                let ports = listener.as_ref()?;
                let port = if group.name == main { ports.main } else { ports.global? };
                crate::node_diagnosis::check_stall(port, &ports.password).await
            };
            let (delay, result) = tokio::join!(ping, transfer);
            if !current() {
                return None;
            }
            let (dead, stalled) = history.observe(generation, &group.name, &group.now, delay == Some(None), result == Some(false));
            if !dead && !stalled {
                *state = history;
                return None;
            }

            // A failed transfer alone is insufficient during an outage. Ask Mihomo
            // for a HEAD through each candidate to the very same HTTPS resource.
            // With transfer checks enabled, allow two six-second rounds.
            // A stall uses two batches of eight or one of sixteen per URL.
            // Latency alone compares both full batches before choosing.
            let limit = if stalled { 2 * BATCH } else if listener.is_some() { 2 * FULL_BATCH } else { usize::MAX };
            let candidates = history.candidates(&snap, group, stalled, limit);
            let mut best = None;
            if stalled {
                let url = format!("https://{}/__down?bytes=32768", crate::node_diagnosis::HOST);
                best = fastest(&api, &candidates, &url, !dead).await;
            }
            if dead && best.is_none() {
                best = fastest(&api, &candidates, ping_url.as_deref()?, false).await;
            }
            let Some(best) = best else {
                // No fresh alternative answered. Include previous servers in
                // the next bounded attempt instead of waiting out the cooldown.
                if stalled {
                    history.avoid.clear();
                }
                *state = history;
                return None;
            };
            Some((group.now.clone(), best, history, stalled))
        };
        let (chosen, best, mut history, stalled) = tokio::select! {
            biased;
            _ = changed.changed() => return None,
            _ = stopped.changed() => return None,
            result = sample => result?,
        };

        // Hold both locks for the final controller read and PUT. A stop raises
        // its epoch before waiting for the run lock.
        let run = self.run.try_lock().ok()?;
        let r = run.as_ref()?;
        if r.id != generation.run || r.main_group != main || r.known.mode != mode || !current() {
            return None;
        }
        let fresh = tokio::select! {
            biased;
            _ = changed.changed() => return None,
            _ = stopped.changed() => return None,
            snap = timeout(CONTROLLER, api.proxies()) => snap.ok()?.ok()?,
        };
        let group = manual(&fresh, &main, mode)?;
        if group.name != history.selector || group.now != chosen || !group.all.contains(&best) || !server(&fresh, &best) || !current() {
            return None;
        }
        timeout(CONTROLLER, api.select(&group.name, &best)).await.ok()?.ok()?;
        if stalled {
            history.avoid.insert(chosen.clone(), Instant::now() + RETRY_AFTER);
        }
        history.selected.clone_from(&best);
        history.ping_failed = false;
        history.transfer_failed = false;
        history.cursor = 0;
        *state = history;
        // The PUT has committed. Don't keep a user's next choice waiting on
        // cleanup, or continue closing connections after a disconnect.
        tokio::select! {
            biased;
            _ = changed.changed() => {}
            _ = stopped.changed() => {}
            _ = timeout(CONTROLLER, api.close_via(&group.name)) => {}
        }
        Some((chosen, best))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::json;
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;
    use crate::engine::{CoreKind, drain};
    use crate::store::Settings;

    #[derive(Default)]
    struct Controller {
        selected: String,
        global: String,
        latency_only: bool,
        offline: bool,
        replace_during_test: bool,
        members: Vec<String>,
        delays: Option<HashMap<String, u32>>,
        requests: Vec<String>,
    }

    impl Controller {
        fn answer(&mut self, line: &str, body: &[u8]) -> serde_json::Value {
            self.requests.push(line.trim().to_owned());
            match line.split_whitespace().nth(1).unwrap() {
                "/proxies" => {
                    let mut proxies = json!({
                        "GLOBAL": {"type":"Selector", "now":self.global, "all":["PROXY","Auto","A","C",ANTI_DPI_PROXY,"Socks"]},
                        (ANTI_DPI_PROXY): {"type":"Socks5"},
                        "Socks": {"type":"Socks5"},
                        "PROXY": {"type":"Selector", "now":self.selected,
                            "all":["DIRECT","Auto","A","B1","B2","B3","B4","B5","B6","B7","B8","C"]},
                        "DIRECT": {"type":"Direct"},
                        "Auto": {"type":"URLTest", "now":"A", "all":["A","C"]},
                        "A": {"type":"Vless"},
                        "C": {"type":"Vless"}
                    });
                    for i in 1..=8 {
                        proxies[format!("B{i}")] = json!({"type":"Trojan"});
                    }
                    if !self.members.is_empty() {
                        proxies["PROXY"]["all"] = json!(self.members);
                        for name in &self.members {
                            proxies[name.as_str()] = json!({"type":"Trojan"});
                        }
                    }
                    json!({"proxies":proxies})
                }
                path @ ("/proxies/PROXY" | "/proxies/GLOBAL") => {
                    let value: serde_json::Value = serde_json::from_slice(body).unwrap();
                    let selected = if path == "/proxies/GLOBAL" { &mut self.global } else { &mut self.selected };
                    *selected = value["name"].as_str().unwrap().into();
                    json!({})
                }
                "/connections" => json!({"connections":[
                    {"id":"via","chains":["A","PROXY"]}, {"id":"other","chains":["DIRECT"]}
                ]}),
                path if self.delays.is_some() && path.contains("/delay?") => {
                    let name = path.split('/').nth(2).unwrap();
                    json!({"delay":self.delays.as_ref().unwrap().get(name)})
                }
                "/proxies/C/delay?timeout=5000&url=https%3A%2F%2Flatency.example%2F204" if self.latency_only => json!({"delay":42}),
                path if self.latency_only && path.contains("/delay?") => json!({}),
                path if path.starts_with("/proxies/A/delay?") => json!({"delay":10}),
                "/proxies/C/delay?timeout=5000&url=https%3A%2F%2Fspeed.cloudflare.com%2F__down%3Fbytes%3D32768"
                    if !self.offline => {
                        if self.replace_during_test {
                            self.selected = "B1".into();
                        }
                        json!({"delay":23})
                    }
                _ => json!({}),
            }
        }
    }

    async fn fixture(dir: &std::path::Path, auto_switch: bool) -> (Arc<Engine>, Arc<Mutex<Controller>>, TcpListener) {
        let controller = Arc::new(Mutex::new(Controller { selected: "A".into(), global: "PROXY".into(), ..Default::default() }));
        let served = controller.clone();
        let http = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = http.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((socket, _)) = http.accept().await {
                let mut stream = BufReader::new(socket);
                let mut line = String::new();
                if stream.read_line(&mut line).await.unwrap_or_default() == 0 {
                    continue;
                }
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    stream.read_line(&mut header).await.unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some((key, value)) = header.split_once(':') && key.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; length];
                stream.read_exact(&mut body).await.unwrap();
                let reply = served.lock().unwrap().answer(&line, &body).to_string();
                let _ = stream.get_mut().write_all(format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).as_bytes()).await;
            }
        });

        let engine = Engine::new(dir).unwrap();
        engine.change_settings(|s| {
            s.system_proxy = false;
            s.auto_switch = auto_switch;
            s.core.switch_on_stall = true;
            s.selections.insert("/PROXY".into(), "A".into());
            Ok(())
        }).unwrap();
        let socks = TcpListener::bind("127.0.0.1:0").await.unwrap();
        drain::tests::connected(&engine, Some(Mihomo::new(port, "test")), CoreKind::Mihomo, 60).await;
        {
            let mut run = engine.run.lock().await;
            let r = run.as_mut().unwrap();
            r.tun_active = true;
            r.live = None;
            r.stall = Some(Listeners { main: socks.local_addr().unwrap().port(), global: None, password: "fixture".into() });
        }
        (engine, controller, socks)
    }

    async fn login(socks: &TcpListener) -> TcpStream {
        let (mut socket, _) = socks.accept().await.unwrap();
        let mut greeting = [0; 3];
        socket.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [5, 1, 2]);
        socket.write_all(&[5, 2]).await.unwrap();
        let mut auth = [0; 14];
        socket.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x04kova\x07fixture");
        socket
    }

    async fn fail(engine: &Engine, socks: &TcpListener) -> Option<(String, String)> {
        let refuse = async {
            let mut socket = login(socks).await;
            socket.write_all(&[1, 0]).await.unwrap();
            let mut target = [0; 27];
            socket.read_exact(&mut target).await.unwrap();
            assert_eq!(&target, b"\x05\x01\x00\x03\x14speed.cloudflare.com\x01\xbb");
            socket.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]).await.unwrap();
        };
        timeout(Duration::from_secs(5), async { tokio::join!(engine.check_node(), refuse).0 }).await.unwrap()
    }

    #[tokio::test]
    async fn second_failure_switches_even_with_good_pings_or_with_pings_off() {
        for auto_switch in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (engine, controller, socks) = fixture(dir.path(), auto_switch).await;
            assert_eq!(fail(&engine, &socks).await, None);
            assert_eq!(controller.lock().unwrap().selected, "A");
            assert_eq!(fail(&engine, &socks).await, Some(("A".into(), "C".into())));
            assert_eq!(Settings::load(&engine.paths).selections["/PROXY"], "A");
            {
                let c = controller.lock().unwrap();
                assert_eq!(c.selected, "C", "the ninth candidate works");
                assert_eq!(c.requests.iter().filter(|s| s.starts_with("GET /proxies/A/delay?")).count(), if auto_switch { 2 } else { 0 });
                assert!(!c.requests.iter().any(|s| s.contains("/DIRECT/") || s.contains("/Auto/")));
                assert!(c.requests.iter().any(|s| s.starts_with("DELETE /connections/via ")));
                assert!(!c.requests.iter().any(|s| s.starts_with("DELETE /connections/other ")));
            }
            // A still answers HEAD. Don't immediately go back to it.
            assert_eq!(fail(&engine, &socks).await, None);
            assert_eq!(fail(&engine, &socks).await, None);
            assert_eq!(controller.lock().unwrap().selected, "C");
            // The fresh alternatives all failed. Reconsider A on the next attempt.
            assert_eq!(fail(&engine, &socks).await, None);
            assert_eq!(fail(&engine, &socks).await, Some(("C".into(), "A".into())));
        }
    }

    // A local login failure skips the transfer, leaving only the latency failure.
    async fn latency_check(engine: &Engine, socks: &TcpListener) -> Option<(String, String)> {
        timeout(LATENCY, async {
            if !engine.settings().core.switch_on_stall {
                return engine.check_node().await;
            }
            let reject = async { login(socks).await.write_all(&[1, 1]).await.unwrap() };
            tokio::join!(engine.check_node(), reject).0
        }).await.unwrap()
    }

    #[tokio::test]
    async fn latency_only_failure_with_stall_checks_compares_both_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, controller, socks) = fixture(dir.path(), true).await;
        {
            let mut c = controller.lock().unwrap();
            c.members = std::iter::once("A".into()).chain((1..=33).map(|i| format!("B{i}"))).collect();
            c.delays = Some(HashMap::from([("B1".into(), 90), ("B17".into(), 10), ("B33".into(), 1)]));
        }
        assert_eq!(latency_check(&engine, &socks).await, None);
        assert_eq!(latency_check(&engine, &socks).await, Some(("A".into(), "B17".into())));
        assert!(engine.node_checks.lock().await.avoid.is_empty());
        assert!(!controller.lock().unwrap().requests.iter().any(|r| r.contains("/B33/delay?")));
    }

    #[tokio::test]
    async fn latency_search_rotates_after_an_outage_only_with_transfer_checks() {
        for stall in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let (engine, controller, socks) = fixture(dir.path(), true).await;
            engine.settings.write().unwrap().core.switch_on_stall = stall;
            {
                let mut c = controller.lock().unwrap();
                c.members = std::iter::once("A".into()).chain((1..=33).map(|i| format!("B{i}"))).collect();
                c.delays = Some(HashMap::from([("B33".into(), 12)]));
            }
            if stall {
                assert_eq!(latency_check(&engine, &socks).await, None);
                assert_eq!(latency_check(&engine, &socks).await, None);
            }
            assert_eq!(latency_check(&engine, &socks).await, None);
            assert_eq!(latency_check(&engine, &socks).await, Some(("A".into(), "B33".into())));
        }
    }

    #[tokio::test]
    async fn stalled_pair_retests_the_only_other_server_and_requires_a_reply() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, controller, socks) = fixture(dir.path(), false).await;
        controller.lock().unwrap().members = vec!["A".into(), "C".into()];
        assert_eq!(fail(&engine, &socks).await, None);
        assert_eq!(fail(&engine, &socks).await, Some(("A".into(), "C".into())));
        controller.lock().unwrap().delays = Some(HashMap::from([("A".into(), 12)]));
        assert_eq!(fail(&engine, &socks).await, None);
        assert_eq!(fail(&engine, &socks).await, Some(("C".into(), "A".into())));
        controller.lock().unwrap().delays = Some(HashMap::new());
        assert_eq!(fail(&engine, &socks).await, None);
        assert_eq!(fail(&engine, &socks).await, None);
        assert_eq!(controller.lock().unwrap().selected, "A");
    }

    #[tokio::test]
    async fn anti_dpi_helper_is_neither_a_manual_server_nor_a_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, controller, _socks) = fixture(dir.path(), false).await;
        controller.lock().unwrap().global = "A".into();
        let mut snap = engine.mihomo().await.unwrap().proxies().await.unwrap();
        let group = manual(&snap, "PROXY", Mode::Global).unwrap();
        assert_eq!(snap.proxies[ANTI_DPI_PROXY].kind, "Socks5");
        assert!(group.all.iter().any(|name| name == ANTI_DPI_PROXY));
        assert_eq!(History::default().candidates(&snap, group, true, 2 * BATCH), ["C", "Socks"]);

        snap.groups.iter_mut().find(|g| g.name == "GLOBAL").unwrap().now = ANTI_DPI_PROXY.into();
        assert!(manual(&snap, "PROXY", Mode::Global).is_none());
    }

    #[tokio::test]
    async fn global_uses_the_listener_and_selector_that_own_the_server() {
        for selected in ["A", "PROXY"] {
            let dir = tempfile::tempdir().unwrap();
            let (engine, controller, main) = fixture(dir.path(), false).await;
            let global = TcpListener::bind("127.0.0.1:0").await.unwrap();
            controller.lock().unwrap().global = selected.into();
            engine.settings.write().unwrap().core.mode = Mode::Global;
            {
                let mut run = engine.run.lock().await;
                let r = run.as_mut().unwrap();
                r.known.mode = Mode::Global;
                r.stall.as_mut().unwrap().global = Some(global.local_addr().unwrap().port());
            }

            let socks = if selected == "A" { &global } else { &main };
            assert_eq!(fail(&engine, socks).await, None);
            assert_eq!(fail(&engine, socks).await, Some(("A".into(), "C".into())));
            let c = controller.lock().unwrap();
            let expected = if selected == "A" { ("C", "A") } else { ("PROXY", "C") };
            assert_eq!((c.global.as_str(), c.selected.as_str()), expected);
        }
    }

    #[tokio::test]
    async fn dead_and_stalled_falls_back_to_configured_latency_after_cloudflare_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, controller, socks) = fixture(dir.path(), true).await;
        engine.settings.write().unwrap().core.test_url = "https://latency.example/204".into();
        controller.lock().unwrap().latency_only = true;

        assert_eq!(fail(&engine, &socks).await, None);
        assert_eq!(fail(&engine, &socks).await, Some(("A".into(), "C".into())));
        let c = controller.lock().unwrap();
        assert_eq!(c.selected, "C");
        let probes: Vec<_> = c.requests.iter()
            .filter(|r| r.starts_with("GET /proxies/A/delay?") || r.starts_with("GET /proxies/C/delay?"))
            .map(|r| r.split_whitespace().nth(1).unwrap()).collect();
        let current = "/proxies/A/delay?timeout=5000&url=https%3A%2F%2Flatency.example%2F204";
        assert_eq!(probes, [
            current, current,
            "/proxies/C/delay?timeout=5000&url=https%3A%2F%2Fspeed.cloudflare.com%2F__down%3Fbytes%3D32768",
            "/proxies/C/delay?timeout=5000&url=https%3A%2F%2Flatency.example%2F204",
        ]);
    }

    #[tokio::test]
    async fn watchdog_teardown_cancels_a_pending_probe() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, controller, socks) = fixture(dir.path(), false).await;
        let id = engine.run_id().await.unwrap();
        let pending = tokio::spawn({
            let engine = engine.clone();
            async move { engine.check_node().await }
        });
        let mut socket = timeout(CONTROLLER, login(&socks)).await.unwrap();
        engine.take_down(id, "fixture exited".into()).await;
        // The socket is still open at our end. Cancellation must beat the 10 s login timeout.
        assert_eq!(timeout(CONTROLLER, pending).await.unwrap().unwrap(), None);
        match timeout(CONTROLLER, socket.read(&mut [0])).await.unwrap() {
            Ok(n) => assert_eq!(n, 0),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset),
        }
        assert!(!controller.lock().unwrap().requests.iter().any(|r| r.starts_with("PUT ")));
    }

    #[tokio::test]
    async fn manual_direct_cancels_a_pending_login_before_connect() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, controller, socks) = fixture(dir.path(), false).await;
        assert_eq!(fail(&engine, &socks).await, None);
        let pending = tokio::spawn({
            let engine = engine.clone();
            async move { engine.check_node().await }
        });
        let mut socket = timeout(CONTROLLER, login(&socks)).await.unwrap();
        assert!(engine.run.try_lock().is_ok());
        assert!(engine.selecting.try_read().is_err());
        timeout(CONTROLLER, engine.select("PROXY", "DIRECT")).await.unwrap().unwrap();
        assert_eq!(pending.await.unwrap(), None);
        match timeout(CONTROLLER, socket.read(&mut [0])).await.unwrap() {
            Ok(n) => assert_eq!(n, 0, "a SOCKS CONNECT followed the cancelled login"),
            Err(e) => assert_eq!(e.kind(), std::io::ErrorKind::ConnectionReset),
        }
        assert_eq!(controller.lock().unwrap().selected, "DIRECT");
        assert_eq!(engine.check_node().await, None);
        engine.select("PROXY", "A").await.unwrap();
        assert_eq!(fail(&engine, &socks).await, None);
    }

    #[tokio::test]
    async fn unavailable_listener_breaks_the_streak_and_an_outage_does_not_switch() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, controller, socks) = fixture(dir.path(), false).await;
        assert_eq!(fail(&engine, &socks).await, None);
        let reject = async { login(&socks).await.write_all(&[1, 1]).await.unwrap() };
        let (result, ()) = timeout(CONTROLLER, async { tokio::join!(engine.check_node(), reject) }).await.unwrap();
        assert_eq!(result, None);
        assert_eq!(fail(&engine, &socks).await, None);
        controller.lock().unwrap().offline = true;
        assert_eq!(fail(&engine, &socks).await, None);
        assert_eq!(controller.lock().unwrap().selected, "A");
    }

    #[tokio::test]
    async fn stale_selector_and_settings_changes_cannot_finish_a_switch() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, controller, socks) = fixture(dir.path(), false).await;
        assert_eq!(fail(&engine, &socks).await, None);
        // Off and back on between samples is still a different streak.
        for enabled in [false, true] {
            engine.change_settings(|s| {
                s.core.switch_on_stall = enabled;
                Ok(())
            }).unwrap();
        }
        assert_eq!(fail(&engine, &socks).await, None);
        // A controller change outside the engine during the candidate test
        // must be noticed by the last read, even without a revision change.
        controller.lock().unwrap().replace_during_test = true;
        assert_eq!(fail(&engine, &socks).await, None);
        let c = controller.lock().unwrap();
        assert_eq!(c.selected, "B1");
        assert!(!c.requests.iter().any(|r| r.starts_with("PUT ")));
    }

    #[tokio::test]
    async fn only_manual_routes_in_use_are_eligible() {
        let dir = tempfile::tempdir().unwrap();
        let (engine, _, _socks) = fixture(dir.path(), false).await;
        let mut snap = engine.mihomo().await.unwrap().proxies().await.unwrap();
        assert!(manual(&snap, "PROXY", Mode::Rule).is_some());
        assert!(manual(&snap, "PROXY", Mode::Direct).is_none());
        assert!(manual(&snap, "PROXY", Mode::Global).is_some());
        snap.groups.iter_mut().find(|g| g.name == "GLOBAL").unwrap().now = "Auto".into();
        assert!(manual(&snap, "PROXY", Mode::Global).is_none());
        assert!(manual(&snap, "Auto", Mode::Rule).is_none());
        for selected in ["Auto", "DIRECT", "missing"] {
            snap.groups.iter_mut().find(|g| g.name == "PROXY").unwrap().now = selected.into();
            assert!(manual(&snap, "PROXY", Mode::Rule).is_none());
        }
    }

    #[test]
    fn only_consecutive_failures_of_the_same_kind_and_choice_count() {
        let mut history = History::default();
        let mut g = Generation { run: 1, stop: 0, revision: 0 };
        let neither = (false, false);
        assert_eq!(history.observe(g, "PROXY", "A", true, false), neither);
        assert_eq!(history.observe(g, "PROXY", "A", false, true), neither);
        assert_eq!(history.observe(g, "PROXY", "A", false, false), neither);
        assert_eq!(history.observe(g, "PROXY", "A", false, true), neither);
        assert_eq!(history.observe(g, "PROXY", "B", false, true), neither);
        g.run += 1;
        assert_eq!(history.observe(g, "PROXY", "B", false, true), neither);
        g.revision += 1;
        assert_eq!(history.observe(g, "PROXY", "B", true, true), neither);
        g.stop += 1;
        assert_eq!(history.observe(g, "PROXY", "B", true, true), neither);
        assert_eq!(history.observe(g, "PROXY", "B", true, false), (true, false));
    }
}

//! "Keep direct connections alive after disconnecting": on the user's disconnect the
//! proxy is released and everything that goes through a server ends, but the core stays,
//! in Direct mode and with no server left in its config, until the connections that went
//! direct at that moment have ended or the time limit passes. Meanwhile Kova counts as
//! disconnected: the core is not in `run`, so nothing reconnects, reloads or switches
//! servers on it.

use std::collections::HashSet;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, SystemTime};

use kova_core::compat::CoreKind;
use kova_core::gen_mihomo;
use kova_core::options::{Mode, RuntimeOptions};

use super::{Engine, Event, Front, Live, Running};
use crate::cores;
use crate::mihomo_api::{Connection, Mihomo};

/// How often the draining core is looked at.
const LOOK: Duration = Duration::from_millis(if cfg!(test) { 50 } else { 3000 });
/// A gap between two looks longer than this means the computer slept.
const SLEPT: Duration = Duration::from_secs(30);
/// How long the core may take to answer before Kova stops it.
const ANSWER: Duration = Duration::from_secs(5);
/// How long it may take to load the config without servers.
const LOAD: Duration = Duration::from_secs(15);
/// How often that config is loaded, and the pause between. Mihomo ends the health checks
/// of the groups and providers it no longer has only when Go's garbage collector gets to
/// them, which each load runs once, and a group inside a group takes a round more. Without
/// this a `url-test` group with `lazy: false` goes on checking its servers.
const LOADS: usize = 8;
const BETWEEN_LOADS: Duration = Duration::from_millis(if cfg!(test) { 1 } else { 100 });

/// A core that stays after a disconnect. It is made, looked at and stopped only while the
/// `run` lock is held.
pub(super) struct Draining {
    run: Running,
    /// The connections it stays for; later ones don't extend it.
    keep: HashSet<String>,
    deadline: SystemTime,
    /// The stop count as the disconnect raised it: any other means a `stop` since.
    epoch: u64,
}

/// Whether a connection is one to leave open: it exits direct, and is not a helper core's
/// own (`helpers`), which is on its way to a server. One with no known route is not.
fn stays(c: &Connection, helpers: &[String]) -> bool {
    c.chains.last().is_some_and(|exit| exit == "DIRECT") && !helpers.iter().any(|h| h.eq_ignore_ascii_case(&c.process))
}

/// Whether the core options differ in anything but the mode. A core left for direct
/// connections was made with the old ones and takes no changes, so any such change ends
/// it: LAN sharing turned off must not leave it listening to the network.
pub(super) fn differ_beyond_mode(a: &RuntimeOptions, b: &RuntimeOptions) -> bool {
    RuntimeOptions { mode: b.mode, ..a.clone() } != *b
}

/// Put the core in Direct mode and close whatever does not go direct. Returns the ids of
/// the connections left, once none of them is any other kind.
async fn only_direct(api: &Mihomo, helpers: &[String]) -> crate::Result<HashSet<String>> {
    api.set_mode(Mode::Direct).await?;
    // More than once: a connection through a server may just have been in the making.
    for _ in 0..3 {
        let (direct, other): (Vec<Connection>, Vec<Connection>) = api.connections().await?.connections.into_iter().partition(|c| stays(c, helpers));
        if other.is_empty() {
            return Ok(direct.into_iter().map(|c| c.id).collect());
        }
        api.close_each(other.into_iter().map(|c| c.id).collect()).await;
    }
    Err(crate::Error::Core("connections through the server could not be closed".into()))
}

impl Engine {
    /// Disconnect because the user asked to. With `keep_direct` on and connections going
    /// direct, the core stays for those (see [`Status::draining`](super::Status::draining));
    /// otherwise, and when asked again while it stays, this is [`Engine::stop`]. Every
    /// other reason to disconnect calls `stop`.
    pub async fn disconnect(&self) -> crate::Result<()> {
        self.lift_hold();
        // A `stop` from here on, as a quit makes, doesn't wait for the core to be kept. The
        // count is the one this raise made, so no `stop` can come in between.
        let epoch = self.raise_stop_epoch();
        let mut run = self.run.lock().await;
        // Again under the lock: a dropped connection cleaned up meanwhile sets the hold.
        self.lift_hold();
        if self.start_draining(&mut run, epoch).await {
            return Ok(());
        }
        self.stop_locked(run).await
    }

    /// What `work` gives, or `None` once a `stop` has come in after `epoch`: it waits for
    /// the `run` lock, which a slow core must not keep from it.
    async fn unless_stopped<T>(&self, epoch: u64, work: impl Future<Output = T>) -> Option<T> {
        let mut stops = self.stops.subscribe();
        tokio::select! {
            biased;
            _ = stops.wait_for(|e| *e != epoch) => None,
            done = work => Some(done),
        }
    }

    /// Release the connection but keep the core for what goes direct. `false` when that
    /// doesn't apply, any step failed or a `stop` came in after `epoch`: the caller then
    /// disconnects fully, which also undoes what was done here.
    async fn start_draining(&self, run: &mut Option<Running>, epoch: u64) -> bool {
        let settings = self.settings();
        // On Android the core is the VPN itself.
        if !settings.keep_direct || cfg!(target_os = "android") || self.is_kept_disconnected() {
            return false;
        }
        let Some(r) = run.as_mut() else { return false };
        if r.front_kind != CoreKind::Mihomo {
            return false;
        }
        let Some(api) = r.api.clone() else { return false };
        // Without what its config was made from, the servers can't be taken out of it.
        let Some(live) = r.live.as_deref().cloned() else { return false };
        // A Mihomo that has exited leaves its port to whoever takes it.
        if let Front::Local(p) = &mut r.front
            && p.exited().is_some()
        {
            return false;
        }
        let helpers: Vec<String> = [(r.sidecar.is_some(), CoreKind::Xray), (r.shoes.is_some(), CoreKind::Shoes)]
            .into_iter()
            .filter(|(runs, _)| *runs)
            .map(|(_, core)| cores::binary_name(core).to_string())
            .collect();
        let Some(Ok(Ok(open))) = self.unless_stopped(epoch, tokio::time::timeout(ANSWER, api.connections())).await else { return false };
        if !open.connections.iter().any(|c| stays(c, &helpers)) {
            return false;
        }
        self.set_status(|s| s.busy = true);
        // The watchdog, smart routing and the live figures end with the connection.
        for task in r.tasks.drain(..) {
            task.abort();
        }
        // So does a latency test still going through the servers.
        self.delay_run.fetch_add(1, SeqCst);
        if self.release_proxy().is_err() {
            // The full disconnect tries again and reports it.
            return false;
        }
        // The helper cores only lead to servers.
        if let Some(sidecar) = r.sidecar.take() {
            sidecar.stop().await;
        }
        if let Some(shoes) = r.shoes.take() {
            shoes.stop().await;
        }
        let _choice = self.changing_selection().await;
        let keep = match self.unless_stopped(epoch, tokio::time::timeout(ANSWER, only_direct(&api, &helpers))).await {
            Some(Ok(Ok(keep))) if !keep.is_empty() => keep,
            Some(Ok(Err(e))) => {
                self.drain_log("warning", format!("the direct connections can't be kept, disconnecting fully: {e}"));
                return false;
            }
            _ => return false,
        };
        let built_with = live.settings.clone();
        let service = matches!(r.front, Front::Service(_));
        let keep = match self.unless_stopped(epoch, tokio::time::timeout(LOAD, self.drop_servers(&api, live, service, &helpers, keep))).await {
            Some(Ok(Ok(keep))) if !keep.is_empty() => keep,
            Some(Ok(Err(e))) => {
                self.drain_log("warning", format!("the servers can't be taken out of the core, disconnecting fully: {e}"));
                return false;
            }
            _ => return false,
        };
        let Some(r) = run.take() else { return false };
        let (id, open) = (r.id, keep.len());
        let minutes = settings.keep_direct_minutes.clamp(1, 60);
        let deadline = SystemTime::now() + Duration::from_secs(u64::from(minutes) * 60);
        *self.draining.lock().unwrap() = Some(Draining { run: r, keep, deadline, epoch });
        self.set_status(|s| {
            s.running = false;
            s.busy = false;
            s.core = None;
            s.sidecar = false;
            s.since = None;
            s.tun_active = false;
            s.warning = None;
            s.draining = Some(open);
        });
        self.emit(Event::Traffic { up: 0, down: 0, up_total: 0, down_total: 0 });
        self.drain_log("info", format!("disconnected; the core stays for {open} direct connections, at most {minutes} min"));
        self.watch_draining(id, api);
        // A setting stored while this was under way found the connection still up, so
        // `apply_change_from` did not end the wait.
        if differ_beyond_mode(&self.settings().core.without_rule_metadata(), &built_with) {
            self.stop_draining(run).await;
        }
        true
    }

    /// Take everything that leads to a server out of the running core. Direct mode only
    /// routes what comes in: groups would go on checking their servers, and a listener, a
    /// tunnel, a resolver or a provider that names one would go on using it. Returns the
    /// connections of `keep` still open.
    async fn drop_servers(&self, api: &Mihomo, mut live: Live, service: bool, helpers: &[String], keep: HashSet<String>) -> crate::Result<HashSet<String>> {
        live.config = gen_mihomo::direct_only(&live.config).map_err(|e| crate::Error::Config(e.to_string()))?;
        live.files = Vec::new();
        for n in 0..LOADS {
            if n > 0 {
                tokio::time::sleep(BETWEEN_LOADS).await;
            }
            self.load_config(api, &live, service).await?;
        }
        // What was made while the old config still ran.
        let open = only_direct(api, helpers).await?;
        Ok(keep.intersection(&open).cloned().collect())
    }

    fn drain_log(&self, level: &str, message: String) {
        self.emit(Event::Log { source: "kova".into(), level: level.into(), message });
    }

    fn watch_draining(&self, id: u64, api: Mihomo) {
        let me = self.me.clone();
        tokio::spawn(async move {
            let mut last = SystemTime::now();
            loop {
                tokio::time::sleep(LOOK).await;
                let Some(engine) = me.upgrade() else { return };
                // The wall clock: it also moves while the computer sleeps.
                let now = SystemTime::now();
                let slept = now.duration_since(last).is_ok_and(|gap| gap > SLEPT);
                last = now;
                if !engine.look_at_draining(id, &api, slept).await {
                    return;
                }
            }
        });
    }

    /// One look at the draining core `id`, which is stopped when its time is up. `false`
    /// once there is nothing left to watch.
    async fn look_at_draining(&self, id: u64, api: &Mihomo, slept: bool) -> bool {
        // Held throughout, so the core can't be stopped, and another started on its port,
        // while it is being asked.
        let mut run = self.run.lock().await;
        let (exited, keep, deadline, epoch) = {
            let mut draining = self.draining.lock().unwrap();
            let Some(d) = draining.as_mut().filter(|d| d.run.id == id) else { return false };
            // Even an expired core belongs to the stop that raised the epoch.
            if self.stop_epoch() != d.epoch {
                return true;
            }
            // The service's Mihomo is not asked after: one that is gone stops answering.
            let exited = if let Front::Local(p) = &mut d.run.front { p.exited().is_some() } else { false };
            (exited, d.keep.clone(), d.deadline, d.epoch)
        };
        let why = if exited {
            "the core stopped"
        } else if slept {
            "the computer slept"
        } else if SystemTime::now() >= deadline {
            "the time limit passed"
        } else {
            // The mode again too: a change made just before the disconnect may have
            // reached the core after it.
            match self.unless_stopped(epoch, tokio::time::timeout(ANSWER, only_direct(api, &[]))).await {
                // The `stop` ends it, once it has the lock.
                None => return true,
                Some(Ok(Ok(open))) => match keep.intersection(&open).count() {
                    0 => "the direct connections ended",
                    left => {
                        if self.status().draining != Some(left) {
                            self.set_status(|s| s.draining = Some(left));
                        }
                        return true;
                    }
                },
                _ => "the core did not answer",
            }
        };
        self.drain_log("info", format!("{why}; the core is stopped"));
        self.stop_draining(&mut run).await;
        false
    }

    /// Stop a core that stayed after a disconnect, if one did.
    pub async fn end_draining(&self) {
        let mut run = self.run.lock().await;
        self.stop_draining(&mut run).await;
    }

    /// `end_draining` for a caller that holds the `run` lock, which `_run` proves.
    pub(super) async fn stop_draining(&self, _run: &mut Option<Running>) {
        let taken = self.draining.lock().unwrap().take();
        let Some(d) = taken else { return };
        d.run.shutdown().await;
        self.remove_run_configs();
        self.set_status(|s| s.draining = None);
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::{Arc, Mutex};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use kova_core::compat::Plan;

    use super::*;
    use crate::engine::{ProfilePatch, next_run_id};
    use crate::process::CoreProcess;

    fn connection(id: &str, chains: &[&str], process: &str) -> Connection {
        Connection {
            id: id.into(),
            host: String::new(),
            dst: String::new(),
            port: String::new(),
            network: "TCP".into(),
            process: process.into(),
            rule: String::new(),
            chains: chains.iter().map(|c| c.to_string()).collect(),
            upload: 0,
            download: 0,
            start: String::new(),
        }
    }

    #[test]
    fn only_what_exits_direct_stays() {
        let helpers = ["xray.exe".to_string()];
        let stays = |chains: &[&str], process: &str| super::stays(&connection("1", chains, process), &helpers);
        assert!(stays(&["DIRECT"], "game.exe"));
        // Through a group set to DIRECT it still exits direct.
        assert!(stays(&["PROXY", "DIRECT"], ""));
        assert!(!stays(&["PROXY", "HK 01"], "game.exe"));
        assert!(!stays(&["REJECT"], "game.exe"));
        // No known route: not taken to be direct.
        assert!(!stays(&[], "game.exe"));
        // The bridge's own connection to its server.
        assert!(!stays(&["DIRECT"], "Xray.exe"));
    }

    /// A Mihomo controller: its connections, its mode, and whether it closes them.
    #[derive(Default)]
    struct Controller {
        /// (id, exit), as `/connections` lists them.
        open: Vec<(&'static str, &'static str)>,
        mode: String,
        closes_nothing: bool,
        /// The configs loaded into it.
        loaded: Vec<String>,
        refuses_load: bool,
        /// Loading a config ends what is open.
        load_closes: bool,
        /// Requests with this method get no answer; how many came in.
        silent: &'static str,
        unanswered: usize,
    }

    type Shared = Arc<Mutex<Controller>>;

    async fn controller(open: &[(&'static str, &'static str)]) -> (Mihomo, Shared) {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let state = Shared::default();
        state.lock().unwrap().open = open.to_vec();
        let served = state.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let served = served.clone();
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buf = [0u8; 2048];
                    // The whole request: a PATCH's or PUT's body may come after its head.
                    loop {
                        let n = s.read(&mut buf).await.unwrap_or(0);
                        request.extend_from_slice(&buf[..n]);
                        let text = String::from_utf8_lossy(&request);
                        let done = text.split_once("\r\n\r\n").is_some_and(|(head, body)| !(head.starts_with("PATCH") || head.starts_with("PUT")) || body.ends_with('}'));
                        if n == 0 || done {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&request).into_owned();
                    let mut first = request.split_whitespace();
                    let (method, path) = (first.next().unwrap_or_default(), first.next().unwrap_or_default());
                    let silent = {
                        let mut c = served.lock().unwrap();
                        let silent = c.silent == method;
                        c.unanswered += usize::from(silent);
                        silent
                    };
                    if silent {
                        // `s` stays open while this waits.
                        std::future::pending::<()>().await;
                    }
                    let mut status = "200 OK";
                    let body = {
                        let mut c = served.lock().unwrap();
                        match method {
                            "PATCH" => {
                                c.mode = request.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
                                String::new()
                            }
                            "PUT" => {
                                let sent = request.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or_default();
                                let sent: serde_json::Value = serde_json::from_str(sent).unwrap_or_default();
                                if c.refuses_load {
                                    status = "400 Bad Request";
                                } else {
                                    c.loaded.push(sent["payload"].as_str().unwrap_or_default().to_string());
                                    if c.load_closes {
                                        c.open.clear();
                                    }
                                }
                                String::new()
                            }
                            "DELETE" => {
                                if !c.closes_nothing {
                                    c.open.retain(|(id, _)| path != format!("/connections/{id}"));
                                }
                                String::new()
                            }
                            _ => {
                                let list: Vec<_> = c.open.iter().map(|(id, exit)| serde_json::json!({ "id": id, "chains": [exit], "metadata": {} })).collect();
                                serde_json::json!({ "connections": list }).to_string()
                            }
                        }
                    };
                    let _ = s.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                });
            }
        });
        (Mihomo::new(port, "secret"), state)
    }

    /// A harmless program standing in for a core, running about `seconds`.
    fn program(dir: &std::path::Path, seconds: u32) -> CoreProcess {
        #[cfg(windows)]
        let (bin, args) = (std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("PING.EXE"), vec!["-n".to_string(), (seconds + 1).to_string(), "127.0.0.1".to_string()]);
        #[cfg(not(windows))]
        let (bin, args) = (std::path::PathBuf::from("/bin/sleep"), vec![seconds.to_string()]);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        CoreProcess::spawn("mihomo", &bin, &args, dir, &[], Arc::new(|_, _| {})).unwrap()
    }

    const RUNNING: &str = "mixed-port: 7890\nproxies:\n  - {name: S, type: socks5, server: s.example, port: 1}\nproxy-groups:\n  - {name: Auto, type: url-test, proxies: [S]}\nrules:\n  - MATCH,Auto\n";

    /// What a connection of `e` made from [`RUNNING`] would remember.
    fn live(e: &Engine, home: &std::path::Path) -> Live {
        let settings = e.settings().core;
        let plan = Plan { front: CoreKind::Mihomo, bridged: Vec::new(), dropped: Vec::new(), shoes: Vec::new() };
        Live {
            settings: settings.clone(),
            opts: settings,
            profile: e.combined_profile(0),
            body: String::new(),
            localized: String::new(),
            files: Vec::new(),
            planned: plan.clone(),
            plan,
            bridges: Default::default(),
            config: RUNNING.into(),
            sanitize: false,
            home: home.to_path_buf(),
            learner: None,
        }
    }

    /// Make `e` hold a connection whose controller is `api`.
    pub(in crate::engine) async fn connected(e: &Engine, api: Option<Mihomo>, front_kind: CoreKind, seconds: u32) {
        let dir = e.paths.runtime_dir();
        std::fs::create_dir_all(&dir).unwrap();
        let front = Front::Local(program(&dir, seconds));
        let live = Some(Box::new(live(e, &dir)));
        *e.run.lock().await = Some(Running { id: next_run_id(), front, front_kind, sidecar: None, shoes: None, protected_programs: Vec::new(), tasks: Vec::new(), api, nodes: Vec::new(), clash: None, live, known: Default::default(), metrics_port: 0, main_group: "PROXY".into(), stall: None, tun_active: false, warning: None, probe: None, geodata: Default::default(), ended: false, unheard: false });
        e.set_status(|s| {
            s.running = true;
            s.core = Some(front_kind);
        });
    }

    fn engine(dir: &std::path::Path) -> Arc<Engine> {
        let e = Engine::new(dir).unwrap();
        {
            let mut s = e.settings.write().unwrap();
            s.system_proxy = false;
            s.keep_direct = true;
        }
        e
    }

    const MIXED: &[(&str, &str)] = &[("game", "DIRECT"), ("web", "HK 01"), ("ad", "REJECT")];

    /// Connected, with a direct, a proxied and a rejected connection, then disconnected.
    async fn draining(e: &Engine) -> Shared {
        let (api, c) = controller(MIXED).await;
        connected(e, Some(api), CoreKind::Mihomo, 60).await;
        e.disconnect().await.unwrap();
        assert_eq!(e.status().draining, Some(1), "{:?}", e.status());
        c
    }

    async fn fully_stopped(e: &Engine) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while e.status().draining.is_some() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("the draining core stops");
        let st = e.status();
        assert!(!st.running && !st.busy && st.error.is_none(), "{st:?}");
        assert!(e.run.lock().await.is_none() && e.draining.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_disconnect_keeps_only_the_direct_connections() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        e.settings.write().unwrap().kill_switch = true;
        let c = draining(&e).await;
        let st = e.status();
        assert!(!st.running && !st.busy && st.core.is_none() && st.since.is_none() && st.error.is_none(), "{st:?}");
        assert!(e.proxy_url().is_none() && e.run.lock().await.is_none() && !e.holding.load(SeqCst));
        assert_eq!(c.lock().unwrap().open, [("game", "DIRECT")], "what goes through a server or is rejected ends at once");
        assert!(c.lock().unwrap().mode.contains("direct"));
        let loaded = c.lock().unwrap().loaded.clone();
        assert_eq!(loaded.len(), LOADS);
        assert!(loaded.iter().all(|l| *l == loaded[0]));
        assert!(loaded[0].contains("MATCH,DIRECT") && !loaded[0].contains("s.example") && !loaded[0].contains("Auto"), "{}", loaded[0]);
        // A connection made afterwards doesn't count, and one that gets through a server
        // after all is closed.
        c.lock().unwrap().open.extend([("later", "DIRECT"), ("late", "HK 01")]);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(e.status().draining, Some(1));
        assert!(!c.lock().unwrap().open.iter().any(|(id, _)| *id == "late"));
        // The one it stayed for ends.
        c.lock().unwrap().open.retain(|(id, _)| *id != "game");
        fully_stopped(&e).await;
    }

    #[tokio::test]
    async fn disconnecting_again_or_stopping_ends_it_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        draining(&e).await;
        e.disconnect().await.unwrap();
        assert!(e.status().draining.is_none() && e.draining.lock().unwrap().is_none());
        draining(&e).await;
        e.stop().await.unwrap();
        assert!(e.status().draining.is_none() && e.draining.lock().unwrap().is_none());
    }

    /// A quit can't wait for a core that is slow to answer, while it is being set up to
    /// stay or looked at: both take longer than a quit is given.
    #[tokio::test]
    async fn stopping_does_not_wait_for_a_core_that_does_not_answer() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let stop_while_unanswered = async |c: &Shared| {
            while c.lock().unwrap().unanswered == 0 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            // Less than the core is given to answer.
            tokio::time::timeout(ANSWER - Duration::from_secs(1), e.stop()).await.expect("stop does not wait").unwrap();
            let st = e.status();
            assert!(!st.running && !st.busy && st.draining.is_none(), "{st:?}");
            assert!(e.run.lock().await.is_none() && e.draining.lock().unwrap().is_none());
        };

        let (api, c) = controller(MIXED).await;
        c.lock().unwrap().silent = "PUT";
        connected(&e, Some(api), CoreKind::Mihomo, 60).await;
        let leaving = tokio::spawn({
            let e = e.clone();
            async move { e.disconnect().await }
        });
        stop_while_unanswered(&c).await;
        leaving.await.unwrap().unwrap();

        let c = draining(&e).await;
        c.lock().unwrap().silent = "GET";
        stop_while_unanswered(&c).await;
    }

    /// A `stop` raises the count before it queues for the lock: a look in between must not
    /// take the lock for a core that may not answer.
    #[tokio::test]
    async fn a_look_does_not_ask_the_core_once_a_stop_is_on_its_way() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let c = draining(&e).await;
        let (id, api) = {
            let draining = e.draining.lock().unwrap();
            let d = draining.as_ref().unwrap();
            (d.run.id, d.run.api.clone().unwrap())
        };
        // The part of a stop before it waits for the lock.
        e.cancel_start();
        c.lock().unwrap().silent = "GET";
        for slept in [false, true] {
            assert!(tokio::time::timeout(Duration::from_secs(1), e.look_at_draining(id, &api, slept)).await.expect("look does not wait"));
        }
        assert_eq!(c.lock().unwrap().unanswered, 0);
        assert!(e.draining.lock().unwrap().is_some(), "the queued stop owns shutdown");
        e.stop().await.unwrap();
        assert!(e.status().draining.is_none() && e.draining.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_connect_ends_it_first() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        draining(&e).await;
        // There is no profile, so the connect itself fails.
        assert!(e.start().await.is_err());
        let st = e.status();
        assert!(st.draining.is_none() && !st.running && !st.busy, "{st:?}");
        assert!(e.draining.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn a_restart_from_before_the_disconnect_leaves_it() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let before = e.stop_epoch();
        draining(&e).await;
        e.restart_at(before).await.unwrap();
        e.start_at(before).await.unwrap();
        e.restart().await.unwrap();
        // What the background loops and Android's network changes do.
        e.reload_if_changed("none").await.unwrap();
        assert!(e.check_node().await.is_none() && !e.refresh_system_proxy());
        e.network_changed(true).await;
        assert_eq!(e.status().draining, Some(1));
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn the_time_limit_and_a_core_that_dies_end_it() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        draining(&e).await;
        e.draining.lock().unwrap().as_mut().unwrap().deadline = SystemTime::now();
        fully_stopped(&e).await;

        e.settings.write().unwrap().kill_switch = true;
        let (api, _c) = controller(MIXED).await;
        connected(&e, Some(api), CoreKind::Mihomo, 1).await;
        e.disconnect().await.unwrap();
        assert_eq!(e.status().draining, Some(1));
        fully_stopped(&e).await;
        assert!(!e.holding.load(SeqCst), "the kill switch holds nothing after a disconnect");
    }

    #[tokio::test]
    async fn a_normal_disconnect_where_keeping_does_not_apply_or_fails() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let check = async |api: Option<Mihomo>, kind: CoreKind, why: &str| {
            connected(&e, api, kind, 60).await;
            e.disconnect().await.unwrap();
            let st = e.status();
            assert!(st.draining.is_none() && !st.running && !st.busy, "{why}: {st:?}");
            assert!(e.run.lock().await.is_none() && e.draining.lock().unwrap().is_none(), "{why}");
        };
        let (api, c) = controller(&[("web", "HK 01")]).await;
        check(Some(api), CoreKind::Mihomo, "nothing goes direct").await;
        assert!(c.lock().unwrap().mode.is_empty());

        check(None, CoreKind::Xray, "Xray in front").await;

        let gone = Mihomo::new(crate::engine::free_port().unwrap(), "secret");
        check(Some(gone), CoreKind::Mihomo, "no answer").await;

        let (api, c) = controller(MIXED).await;
        c.lock().unwrap().closes_nothing = true;
        check(Some(api), CoreKind::Mihomo, "what goes through a server stays open").await;

        let (api, c) = controller(MIXED).await;
        c.lock().unwrap().refuses_load = true;
        check(Some(api), CoreKind::Mihomo, "the core does not take the config without servers").await;

        let (api, c) = controller(MIXED).await;
        c.lock().unwrap().load_closes = true;
        check(Some(api), CoreKind::Mihomo, "loading it ended the direct connections").await;

        e.settings.write().unwrap().keep_direct = false;
        let (api, c) = controller(MIXED).await;
        check(Some(api), CoreKind::Mihomo, "the setting is off").await;
        assert!(c.lock().unwrap().mode.is_empty());
        assert_eq!(c.lock().unwrap().open.len(), 3);
    }

    #[tokio::test]
    async fn turning_it_or_tun_off_and_removing_a_profile_end_it() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let p = e.add_profile("trojan://pw@a.example:443#A\n", Some("A".into())).await.unwrap();
        draining(&e).await;
        // A change that needs nothing of the core leaves it.
        let mut s = e.settings();
        s.connect_on_launch = true;
        e.update_settings(s.clone()).await.unwrap();
        e.edit_profile(&p.id, ProfilePatch { name: Some("B".into()), ..Default::default() }).await.unwrap();
        assert_eq!(e.status().draining, Some(1));
        // The mode: the core stays in Direct mode whatever is chosen.
        s.core.mode = Mode::Global;
        e.update_settings(s.clone()).await.unwrap();
        assert_eq!(e.status().draining, Some(1));
        s.core.tun.enabled = !s.core.tun.enabled;
        e.update_settings(s.clone()).await.unwrap();
        assert!(e.status().draining.is_none(), "TUN was changed");

        // Any other option of the core, LAN sharing for one.
        let mut s = e.settings();
        s.core.allow_lan = true;
        e.update_settings(s.clone()).await.unwrap();
        draining(&e).await;
        s.core.allow_lan = false;
        e.update_settings(s.clone()).await.unwrap();
        assert!(e.status().draining.is_none(), "LAN sharing was turned off");

        draining(&e).await;
        let mut s = e.settings();
        s.keep_direct = false;
        e.update_settings(s.clone()).await.unwrap();
        assert!(e.status().draining.is_none(), "turned off");

        e.settings.write().unwrap().keep_direct = true;
        draining(&e).await;
        e.remove_profile(&p.id).await.unwrap();
        assert!(e.status().draining.is_none(), "a profile was removed");
    }
}

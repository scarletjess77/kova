//! Sequential speed tests. One worker owns the probe lock from admission through
//! the last child exit, even if the command that started it is dropped.

use std::collections::{HashSet, VecDeque};
use std::net::IpAddr;
use std::sync::Arc;

use tokio::sync::{OwnedMutexGuard, oneshot};

use super::{
    COMBINED, Engine, Interruption, Node, ProbeProfile, RuntimeOptions, Server, TcpInterruption, TcpProbe,
    cores, gen_mihomo, resolve_diagnosis, run_tcp_probe,
};
use crate::engine::{Event, NodeView, SpeedBatch};
use crate::{DiagnosisStatus, NodeSpeed};

struct ActiveRun {
    id: String,
    profile: String,
    skipped: Vec<String>,
}

#[derive(Default)]
pub(in crate::engine) struct SpeedRuns {
    active: Option<ActiveRun>,
    // A synchronous cancel can reach the engine before the async start is polled.
    early: VecDeque<String>,
}

fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
}

fn cancelled() -> SpeedBatch {
    SpeedBatch { cancelled: true, results: Vec::new() }
}

struct Batch {
    engine: Arc<Engine>,
    _lock: OwnedMutexGuard<()>,
    interruption: TcpInterruption,
    caller: oneshot::Receiver<()>,
}

impl Drop for Batch {
    fn drop(&mut self) {
        self.engine.speed_runs.lock().unwrap().active = None;
    }
}

impl Engine {
    pub fn cancel_node_speeds(&self, run_id: &str) {
        if !valid_id(run_id) {
            return;
        }
        let mut runs = self.speed_runs.lock().unwrap();
        if runs.active.as_ref().is_some_and(|run| run.id == run_id) {
            self.udp_interrupt.send_replace(Interruption::Stopped);
        } else if !runs.early.iter().any(|id| id == run_id) {
            if runs.early.len() == 32 {
                runs.early.pop_front();
            }
            runs.early.push_back(run_id.into());
        }
    }

    /// Called under the profile/settings write lock. Combined names can change
    /// when a different member is renamed, added, removed or refreshed.
    pub(in crate::engine) fn interrupt_node_speeds(&self, changed: Option<&str>) {
        let runs = self.speed_runs.lock().unwrap();
        if let Some(run) = &runs.active
            && changed.is_none_or(|id| run.profile == id || (run.profile == COMBINED && !run.skipped.iter().any(|skip| skip == id)))
        {
            self.udp_interrupt.send_replace(Interruption::Stopped);
        }
    }

    fn speed_allowed(&self) -> bool {
        self.udp_restriction().is_none() && !self.settings().core.anti_dpi && !self.has_tun_fd() && !self.status().tun_active
    }

    pub async fn test_node_speeds(self: &Arc<Self>, profile_id: &str, names: Vec<String>, run_id: String) -> SpeedBatch {
        if !valid_id(&run_id) || !(1..=10).contains(&names.len())
            || names.iter().enumerate().any(|(i, name)| name.trim().is_empty() || names[..i].contains(name))
        {
            return cancelled();
        }
        let Some((mut batch, caller)) = self.begin_speed_batch(profile_id, run_id) else { return cancelled() };
        let Some(servers) = self.speed_servers(profile_id, &names) else { return cancelled() };
        let result = tokio::spawn(async move { batch.run(servers, resolve_diagnosis).await }).await;
        drop(caller);
        result.unwrap_or_else(|_| cancelled())
    }

    fn begin_speed_batch(self: &Arc<Self>, profile_id: &str, run_id: String) -> Option<(Batch, oneshot::Sender<()>)> {
        let (lock, interruption) = self.begin_tcp_probe()?;
        // Follow the settings writer's lock order. Hold the read guard until
        // registration so a change to Combined membership cannot slip past us.
        let settings = self.settings.read().unwrap();
        let mut runs = self.speed_runs.lock().unwrap();
        if let Some(i) = runs.early.iter().position(|id| id == &run_id) {
            runs.early.remove(i);
            return None;
        }
        let skipped = if profile_id == COMBINED { settings.combined_skip.clone() } else { Vec::new() };
        runs.active = Some(ActiveRun { id: run_id, profile: profile_id.into(), skipped });
        let (caller, dropped) = oneshot::channel();
        let batch = Batch { engine: self.clone(), _lock: lock, interruption, caller: dropped };
        Some((batch, caller))
    }

    pub(in crate::engine) fn probe_node_views(&self, id: &str) -> crate::Result<Vec<NodeView>> {
        let profile = self.probe_profile(id)?;
        let opts = self.settings().core;
        let mut seen = HashSet::new();
        let duplicates: HashSet<_> = profile.nodes.iter().map(|n| &n.name).filter(|name| !seen.insert(*name)).collect();
        let clash = profile.clash.as_deref().map(clash_speed_names);
        Ok(profile.nodes.iter().map(|node| {
            let eligible = !duplicates.contains(&node.name) && profile.speed_candidate(node, &opts).is_some_and(|server| {
                match &clash {
                    Some(names) => names.contains(&node.name),
                    None => server.can_probe(false),
                }
            });
            NodeView::of(node, eligible)
        }).collect())
    }

    /// Revalidate the entire selection against one saved snapshot before any DNS request.
    fn speed_servers(&self, id: &str, names: &[String]) -> Option<Vec<Server>> {
        let settings = self.settings();
        if !self.speed_allowed() || settings.active_profile.as_deref() != Some(id) {
            return None;
        }
        let profile = self.probe_profile(id).ok()?;
        names.iter().map(|name| {
            let mut matching = profile.nodes.iter().filter(|n| n.name == *name);
            let node = matching.next()?;
            if matching.next().is_some() {
                return None;
            }
            profile.speed_candidate(node, &settings.core).filter(|server| server.can_probe(false))
        }).collect()
    }
}

impl ProbeProfile {
    fn speed_candidate(&self, node: &Node, opts: &RuntimeOptions) -> Option<Server> {
        use kova_core::options::{AUTO, FALLBACK, PROXY};
        let name = &node.name;
        if opts.hides_node(node)
            || [AUTO, FALLBACK, PROXY, "DIRECT", "REJECT", "REJECT-DROP", "PASS", "PASS-RULE", "COMPATIBLE", "GLOBAL", gen_mihomo::ANTI_DPI_PROXY]
                .iter().any(|reserved| reserved.eq_ignore_ascii_case(name))
        {
            return None;
        }
        self.server(node)
    }
}

// Avoid parsing the entire YAML once per row. With no providers to rewrite,
// Mihomo's reader still resolves merges and normalizes proxy keys. Check each
// unique entry in isolation, then check profile-wide restrictions once using
// an entry that passed. Actual probes always validate the original document.
fn clash_speed_names(raw: &str) -> HashSet<String> {
    let mut names = HashSet::new();
    let Some(doc) = gen_mihomo::localize_providers(raw, &[]).ok()
        .and_then(|yaml| serde_yaml_ng::from_str::<serde_yaml_ng::Value>(&yaml).ok())
    else { return names };
    let Some(entries) = doc.get("proxies").and_then(|v| v.as_sequence()) else { return names };
    let mut seen = HashSet::new();
    for entry in entries {
        let Some(name) = entry.get("name").and_then(|v| v.as_str()) else { continue };
        if !seen.insert(name) {
            names.remove(name);
            continue;
        }
        let Ok(profile) = serde_yaml_ng::to_string(&[entry]) else { continue };
        let server = Server::Clash { profile: format!("proxies:\n{profile}").into(), name: name.into() };
        if server.can_probe(false) {
            names.insert(name.to_owned());
        }
    }
    if let Some(name) = names.iter().min()
        && !(Server::Clash { profile: raw.into(), name: name.clone() }).can_probe(false)
    {
        names.clear();
    }
    names
}

impl Batch {
    fn stopped(&mut self) -> bool {
        self.interruption.stopped()
            || !matches!(self.caller.try_recv(), Err(oneshot::error::TryRecvError::Empty))
    }

    async fn run(&mut self, servers: Vec<Server>, resolve: impl AsyncFn() -> Result<IpAddr, DiagnosisStatus>) -> SpeedBatch {
        let mut batch = cancelled();
        for server in servers {
            if self.stopped() || !self.engine.speed_allowed() {
                return batch;
            }
            let Some(result) = self.measure(&server, resolve()).await else { return batch };
            if !self.engine.speed_allowed() || !self.publish(&mut batch, result) {
                return batch;
            }
        }
        batch.cancelled = false;
        batch
    }

    fn publish(&mut self, batch: &mut SpeedBatch, result: NodeSpeed) -> bool {
        // Serialize the last cancellation check and event with explicit cancels
        // and profile changes. Never hold this mutex across an await.
        let engine = self.engine.clone();
        let runs = engine.speed_runs.lock().unwrap();
        let Some(run) = &runs.active else { return false };
        if self.stopped() {
            return false;
        }
        engine.emit(Event::NodeSpeed { run_id: run.id.clone(), index: batch.results.len(), result });
        batch.results.push(result);
        true
    }

    async fn measure(&mut self, server: &Server, resolve: impl Future<Output = Result<IpAddr, DiagnosisStatus>>) -> Option<NodeSpeed> {
        let bin = cores::binary_path(&self.engine.paths.cores_dir(), server.core());
        if !bin.is_file() {
            return Some(NodeSpeed::empty(DiagnosisStatus::Unavailable));
        }
        let target = tokio::select! {
            biased;
            _ = self.interruption.changed() => return None,
            _ = &mut self.caller => return None,
            target = resolve => match target {
                Ok(ip) => ip,
                Err(status) => return Some(NodeSpeed::empty(status)),
            }
        };
        let runtime = self.engine.paths.runtime_dir();
        // Keep the original receiver unseen, including during kill_and_reap.
        run_tcp_probe(server, &bin, &runtime, target, self.interruption.clone(), &mut self.caller, TcpProbe::Speed).await.ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    async fn fixture() -> (tempfile::TempDir, Arc<Engine>, String) {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path()).unwrap();
        let links = (1..=11).map(|i| format!("trojan://pw@127.0.0.1:443#N{i}")).collect::<Vec<_>>().join("\n");
        let p = engine.add_profile(&links, Some("Saved".into())).await.unwrap();
        (dir, engine, p.id)
    }

    #[tokio::test]
    async fn speed_picker_and_commands_agree_on_inline_and_generated_servers() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let raw = "proxies:
  - {name: Visible, type: socks5, server: localhost, port: 1080}
  - {name: DE-one, type: socks5, server: localhost, port: 1080}
  - {name: Hidden, type: trojan, server: localhost, port: 443, password: fixture}
  - {name: File, type: socks5, server: localhost, port: 1080, ca: local.pem}
  - {name: Mieru, type: mieru, server: localhost, port: 443}
  - {name: Sudoku, type: sudoku, server: localhost, port: 443}
  - {name: TrustTunnel, type: trusttunnel, server: localhost, port: 443}
  - {name: Native, type: masque, server: localhost, port: 443}
  - {name: Http, type: http, server: localhost, port: 80}
  - {name: DIRECT, type: socks5, server: localhost, port: 1080}
  - {name: Pass-Rule, type: socks5, server: localhost, port: 1080}
  - {name: Group, type: socks5, server: localhost, port: 1080}
  - {name: Twice, type: socks5, server: localhost, port: 1080}
  - {name: Twice, type: socks5, server: localhost, port: 1081}
proxy-groups:
  - {name: Group, type: select, proxies: [Visible]}
";
        let p = e.add_profile(raw, None).await.unwrap();
        {
            let mut settings = e.settings.write().unwrap();
            settings.core.hidden_countries.push("de".into());
            settings.core.hidden_protocols.push("trojan".into());
        }
        let views = e.profile_nodes(&p.id).unwrap();
        assert_eq!(views.len(), 14);
        for view in &views {
            let expected = view.name == "Visible";
            assert_eq!(view.speed_test, expected, "{}", view.name);
            assert_eq!(e.speed_servers(&p.id, std::slice::from_ref(&view.name)).is_some(), expected, "{}", view.name);
        }
        assert!(e.speed_servers(&p.id, &["Visible".into(), "File".into()]).is_none());
        assert!(clash_speed_names(&format!("hosts: {{localhost: 127.0.0.1}}\n{raw}")).is_empty());
        for name in ["File", "Twice", "Group", "Http", "Mieru", "Sudoku", "TrustTunnel", "Native"] {
            let (_, tcp, udp) = e.node_details_with_checks(&p.id, name).unwrap();
            assert!(!tcp && !udp, "{name}");
        }
        e.set_active_profile(COMBINED).await.unwrap();
        for name in ["DE-one", "Hidden", "Mieru", "Sudoku", "TrustTunnel", "Native", "Http"] {
            assert!(e.speed_servers(COMBINED, &[name.into()]).is_none(), "{name}");
        }
    }

    #[tokio::test]
    async fn xray_eligibility_requires_an_isolated_outbound() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let raw = json!({"outbounds": [
            {"tag":"Allowed","protocol":"masque","settings":{"address":"localhost","port":443}},
            {"tag":"Unknown","protocol":"future","settings":{"address":"localhost","port":443}},
            {"tag":"Chained","protocol":"masque","settings":{"address":"localhost","port":443},
                "streamSettings":{"sockopt":{"dialerProxy":"Allowed"}}},
            {"tag":"File","protocol":"masque","settings":{"address":"localhost","port":443},
                "streamSettings":{"tlsSettings":{"certificates":[{"keyFile":"local.pem"}]}}}
        ]});
        let p = e.add_profile(&raw.to_string(), None).await.unwrap();
        let views = e.profile_nodes(&p.id).unwrap();
        assert_eq!(views.len(), 4);
        for view in views {
            let expected = view.name == "Allowed";
            let (_, tcp, udp) = e.node_details_with_checks(&p.id, &view.name).unwrap();
            assert_eq!((view.speed_test, tcp, udp), (expected, expected, expected), "{}", view.name);
            assert_eq!(e.speed_servers(&p.id, &[view.name]).is_some(), expected);
        }
    }

    #[tokio::test]
    async fn vpn_activation_discards_speed_results_even_after_release() {
        let (_dir, e, id) = fixture().await;
        let (mut batch, _caller) = e.begin_speed_batch(&id, "vpn".into()).unwrap();
        e.set_tun_fd(Some(-1));
        assert_eq!(e.take_tun_fd(), Some(-1));
        assert!(batch.stopped());
        assert!(!batch.publish(&mut cancelled(), NodeSpeed::empty(DiagnosisStatus::Failed)));
    }

    #[tokio::test]
    async fn speed_selection_requires_distinct_saved_active_servers() {
        let (_dir, e, id) = fixture().await;
        let names = |n: usize| (1..=n).map(|i| format!("N{i}")).collect::<Vec<_>>();
        let mut events = e.subscribe();
        for bad in [vec![], names(11), vec!["N1".into(), "N1".into()], vec!["N1".into(), "runtime-only".into()]] {
            let batch = e.test_node_speeds(&id, bad, "invalid".into()).await;
            assert!(batch.cancelled && batch.results.is_empty());
        }
        assert!(e.test_node_speeds(&id, names(1), "x".repeat(129)).await.cancelled);
        assert!(events.try_recv().is_err());
        let raw = "proxies:\n  - {name: Saved, type: socks5, server: 127.0.0.1, port: 1080}\n  - {name: DIRECT, type: direct}\nproxy-groups:\n  - {name: Group, type: select, proxies: [Saved]}\n";
        let clash = e.add_profile(raw, Some("Clash".into())).await.unwrap();
        assert!(e.speed_servers(&clash.id, &["Saved".into()]).is_none());
        e.set_active_profile(&clash.id).await.unwrap();
        for name in ["Group", "DIRECT", "provider-only"] {
            assert!(e.speed_servers(&clash.id, &[name.into()]).is_none());
        }
        assert!(matches!(e.speed_servers(&clash.id, &["Saved".into()]).unwrap()[0], Server::Clash { .. }));
        e.set_active_profile(COMBINED).await.unwrap();
        assert!(e.speed_servers(&id, &names(1)).is_none());
        let servers = e.speed_servers(COMBINED, &["N2".into(), "Saved".into(), "N1".into()]).unwrap();
        let order: Vec<_> = servers.iter().map(|s| match s {
            Server::Generated { node, .. } => node.name.as_str(),
            _ => panic!("missing saved server"),
        }).collect();
        assert_eq!(order, ["N2", "Saved", "N1"]);
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn speed_missing_cores_report_in_order_without_downloading() {
        let (_dir, e, id) = fixture().await;
        let mut events = e.subscribe();
        let names = (1..=10).map(|i| format!("N{i}")).collect();
        let batch = e.test_node_speeds(&id, names, "test-10".into()).await;
        assert!(!batch.cancelled);
        assert_eq!(batch.results.len(), 10);
        let empty = json!({"status":"unavailable","bytes":0,"mbps":null});
        for index in 0..10 {
            let event = serde_json::to_value(events.try_recv().unwrap()).unwrap();
            assert_eq!(event, json!({"type":"node_speed","run_id":"test-10","index":index,"result":empty}));
        }
        assert!(events.try_recv().is_err());
        assert_eq!(serde_json::to_value(batch).unwrap(), json!({"cancelled":false,"results":vec![empty; 10]}));
        assert_eq!(std::fs::read_dir(e.paths.cores_dir()).unwrap().count(), 0);
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn speed_startup_failure_reports_unavailable_and_continues() {
        let (_dir, e, id) = fixture().await;
        let mut events = e.subscribe();
        let (mut batch, _caller) = e.begin_speed_batch(&id, "startup".into()).unwrap();
        let server = || Server::Clash {
            name: "Test".into(),
            profile: "proxies: [{name: Test, type: socks5, server: 127.0.0.1, port: 1080}]".into(),
        };
        let bin = cores::binary_path(&e.paths.cores_dir(), server().core());
        std::fs::write(&bin, []).unwrap();
        let result = batch.run(vec![server(), server()], async || {
            // Simulate the helper disappearing after the file check, before spawn.
            std::fs::remove_file(&bin).unwrap();
            Ok("127.0.0.2".parse().unwrap())
        }).await;
        assert!(!result.cancelled);
        assert_eq!(result.results, [NodeSpeed::empty(DiagnosisStatus::Unavailable); 2]);
        for i in 0..2 {
            assert!(matches!(events.try_recv(), Ok(Event::NodeSpeed { index, .. }) if index == i));
        }
        assert!(std::fs::read_dir(e.paths.runtime_dir()).unwrap().next().is_none());
    }

    #[tokio::test]
    async fn speed_cancel_is_scoped_and_preserves_completed_rows() {
        let (_dir, e, id) = fixture().await;
        e.cancel_node_speeds("early");
        assert!(e.test_node_speeds(&id, vec!["N1".into()], "early".into()).await.cancelled);
        let mut events = e.subscribe();
        let (mut batch, _caller) = e.begin_speed_batch(&id, "new".into()).unwrap();
        assert!(e.begin_probe().is_err());
        assert!(e.begin_speed_batch(&id, "overlap".into()).is_none());
        e.cancel_node_speeds("old");
        let first = NodeSpeed { status: DiagnosisStatus::Ok, bytes: 1_000_000, mbps: Some(8.0) };
        let mut partial = cancelled();
        assert!(batch.publish(&mut partial, first));
        e.cancel_node_speeds("new");
        assert!(!batch.publish(&mut partial, first));
        assert!(partial.cancelled);
        assert_eq!(partial.results, [first]);
        assert!(matches!(events.try_recv(), Ok(Event::NodeSpeed { index: 0, .. })));
        assert!(events.try_recv().is_err());
        assert!(e.begin_probe().is_err());
        drop(batch);
        let (mut next, caller) = e.begin_speed_batch(&id, "next".into()).unwrap();
        e.cancel_node_speeds("new");
        assert!(!next.stopped());
        drop(caller);
        assert!(next.stopped());
    }

    #[tokio::test]
    #[ignore = "uses the pinned Mihomo and Xray executables in target/test-cores"]
    async fn speed_cancel_reaps_both_cores_during_loopback_socks_setup() {
        use super::super::{CoreKind, Duration, Ipv4Addr, Path, Protocol, timeout};
        use tokio::io::AsyncReadExt;

        let (_dir, e, id) = fixture().await;
        let mut events = e.subscribe();
        let cache = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/test-cores").canonicalize().unwrap();
        let runtime = tempfile::tempdir_in(cache.parent().unwrap()).unwrap();
        for core in [CoreKind::Mihomo, CoreKind::Xray] {
            let upstream = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
            let node = Node {
                name: "Selected".into(), server: "127.0.0.1".into(), port: upstream.local_addr().unwrap().port(),
                protocol: Protocol::Socks { username: None, password: None },
                transport: kova_core::model::Transport::Tcp, tls: None, udp: false, mux: None,
            };
            let server = Server::Generated { node: Box::new(node), core, approved_authorities: false };
            let bin = cores::binary_path(&cache, core);
            let run_id = format!("speed-{core:?}");
            let (mut batch, _caller) = e.begin_speed_batch(&id, run_id.clone()).unwrap();
            let target = "127.0.0.2".parse().unwrap();
            let probe = run_tcp_probe(&server, &bin, runtime.path(), target, batch.interruption.clone(), &mut batch.caller, TcpProbe::Speed);
            let cancel = async {
                let (mut stream, _) = upstream.accept().await.unwrap();
                // Withhold the SOCKS reply so setup cannot complete before cancellation.
                assert_eq!(stream.read_u8().await.unwrap(), 5);
                e.cancel_node_speeds(&run_id);
                assert!(e.begin_probe().is_err());
                let closed = timeout(Duration::from_secs(3), stream.read_to_end(&mut Vec::new())).await.unwrap();
                if let Err(err) = closed {
                    use std::io::ErrorKind::{ConnectionAborted, ConnectionReset};
                    assert!(matches!(err.kind(), ConnectionReset | ConnectionAborted));
                }
            };
            let (result, ()) = timeout(Duration::from_secs(12), async { tokio::join!(probe, cancel) }).await.unwrap();
            let result = result.unwrap();
            assert_eq!(result, NodeSpeed::empty(DiagnosisStatus::Unavailable), "{core:?}");
            assert!(!batch.publish(&mut cancelled(), result));
            assert!(events.try_recv().is_err());
            assert!(std::fs::read_dir(runtime.path()).unwrap().next().is_none());
            drop(batch);
            assert!(e.begin_probe().is_ok());
        }
    }

    #[tokio::test]
    async fn speed_ignores_refreshes_outside_the_selected_profiles() {
        use crate::engine::update_tests::{set, site};

        let (_dir, e, id) = fixture().await;
        let (base, pages) = site().await;
        set(&pages, "/sub", "trojan://pw@127.0.0.1:443#Other");
        let mut events = e.subscribe();
        let (mut single, _caller) = e.begin_speed_batch(&id, "single".into()).unwrap();
        let other = e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        let changed = json!({"type":"profiles","changed_id":other.id});
        assert_eq!(serde_json::to_value(events.try_recv().unwrap()).unwrap(), changed);
        assert!(!single.stopped());
        drop(single);

        e.settings.write().unwrap().combined_skip.push(other.id.clone());
        e.set_active_profile(COMBINED).await.unwrap();
        assert_eq!(serde_json::to_value(events.try_recv().unwrap()).unwrap(), json!({"type":"profiles"}));
        let (mut combined, _caller) = e.begin_speed_batch(COMBINED, "combined".into()).unwrap();
        set(&pages, "/sub", "trojan://pw@127.0.0.1:443#Updated");
        e.update_profile(&other.id).await.unwrap();
        assert_eq!(serde_json::to_value(events.try_recv().unwrap()).unwrap(), changed);
        assert!(!combined.stopped());
        e.save_profile_content(&id, "trojan://changed@127.0.0.1:443#N1").await.unwrap();
        assert!(combined.stopped());
        assert!(matches!(events.try_recv(), Ok(Event::Profiles { changed_id: Some(changed) }) if changed == id));
        drop(combined);

        let (mut next, _caller) = e.begin_speed_batch(COMBINED, "membership".into()).unwrap();
        e.change_settings(|s| {
            s.combined_skip.clear();
            Ok(())
        }).unwrap();
        assert!(next.stopped());
    }

    #[tokio::test]
    async fn speed_visibility_changes_interrupt_pending_results() {
        let (_dir, e, id) = fixture().await;
        let mut events = e.subscribe();
        for filter in ["country", "protocol"] {
            let (mut batch, _caller) = e.begin_speed_batch(&id, filter.into()).unwrap();
            assert!(!batch.stopped());
            e.change_settings(|s| {
                if filter == "country" {
                    s.core.hidden_countries.push("DE".into());
                } else {
                    s.core.hidden_protocols.push("Trojan".into());
                }
                Ok(())
            }).unwrap();
            assert!(batch.stopped());
            assert!(!batch.publish(&mut cancelled(), NodeSpeed::empty(DiagnosisStatus::Failed)));
        }
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn speed_profile_edits_and_restrictions_invalidate_pending_results() {
        let (_dir, e, id) = fixture().await;
        let (mut batch, _caller) = e.begin_speed_batch(&id, "edit".into()).unwrap();
        e.save_profile_content(&id, "trojan://changed@127.0.0.1:443#N1").await.unwrap();
        assert!(!batch.publish(&mut cancelled(), NodeSpeed::empty(DiagnosisStatus::Failed)));
        drop(batch);
        let (mut batch, _caller) = e.begin_speed_batch(&id, "switch".into()).unwrap();
        e.set_active_profile(COMBINED).await.unwrap();
        e.set_active_profile(&id).await.unwrap();
        assert!(batch.stopped());
        drop(batch);
        e.settings.write().unwrap().core.anti_dpi = true;
        assert!(e.speed_servers(&id, &["N1".into()]).is_none());
        e.settings.write().unwrap().core.anti_dpi = false;
        e.set_status(|s| s.tun_active = true);
        assert!(!e.speed_allowed());
        e.set_status(|s| s.tun_active = false);
        e.holding.store(true, std::sync::atomic::Ordering::Release);
        assert!(e.begin_speed_batch(&id, "blocked".into()).is_none());
    }
}

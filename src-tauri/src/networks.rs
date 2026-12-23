//! Device-local rules for entering a physical network on Windows.

mod windows;

use std::collections::HashSet;
use std::future::Future;
use std::io::{self, Read};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kova_core::options::Mode;
use kova_engine::{Engine, Error, Result};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager, State};
use uuid::Uuid;

pub use windows::routers;

const SAMPLE_PERIOD: Duration = Duration::from_secs(2);
const CONFIRM_ATTEMPTS: usize = 3;
const MAX_RULES: usize = 256;
const MAX_LABEL: usize = 128;
const MAX_FILE_BYTES: u64 = 256 * 1024;
const NETWORK_UNAVAILABLE: &str = "That network is no longer detected";

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Ethernet,
    Wifi,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Ethernet => "Ethernet",
            Self::Wifi => "Wi-Fi",
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Network {
    id: Uuid,
    label: String,
    kind: Kind,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Action {
    Connect,
    Disconnect,
    Rule,
    Global,
    Direct,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Rule {
    #[serde(flatten)]
    network: Network,
    action: Action,
}

#[derive(Serialize)]
pub struct View {
    current: Option<Network>,
    rules: Vec<Rule>,
}

pub struct NetworkRules {
    path: Option<PathBuf>,
    state: Mutex<Current>,
}

#[derive(Default)]
struct Current {
    rules: Vec<Rule>,
    network: Option<Network>,
    candidate: Option<Uuid>,
    candidate_target: ObservedTarget,
    last_detected: Option<Uuid>,
    baseline: Option<Uuid>,
    entry: u64,
    sample: u64,
}

impl Current {
    fn view(&self) -> View {
        View {
            current: self.network.clone(),
            rules: self.rules.clone(),
        }
    }

    fn action(&self, id: Uuid) -> Option<Action> {
        self.rules
            .iter()
            .find(|rule| rule.network.id == id)
            .map(|rule| rule.action)
    }

    fn observe(&mut self, network: Option<Network>, target: ObservedTarget) -> Option<Pending> {
        let id = network.as_ref().map(|network| network.id);
        let stable = id.is_some() && self.candidate == id;
        self.sample = self.sample.wrapping_add(1);
        self.candidate = id;
        // Inconclusive samples break the streak. Only a different ID replaces its target.
        if id.is_some() && self.last_detected != id {
            self.last_detected = id;
            self.candidate_target = target;
        }
        self.network = network.filter(|_| stable);
        let id = id.filter(|id| stable && self.baseline != Some(*id))?;
        let first = self.baseline.replace(id).is_none();
        self.entry = self.entry.wrapping_add(1);
        // Remember entries without rules too, so returning to a saved network can act.
        (!first && self.action(id).is_some()).then_some(Pending {
            id,
            entry: self.entry,
            epoch: self.candidate_target.epoch,
            run_id: self.candidate_target.run_id,
        })
    }

    fn is_current(&self, pending: Pending) -> bool {
        self.entry == pending.entry && self.last_detected == Some(pending.id)
    }

    fn confirmation(
        &self,
        pending: Pending,
        detected: Option<Uuid>,
        target: (u64, Option<u64>),
        kept_disconnected: bool,
        automatic_start: Option<(u64, Option<u64>)>,
    ) -> ControlFlow<Option<Confirmed>> {
        let (epoch, run_id) = target;
        if pending.epoch != epoch || kept_disconnected || !self.is_current(pending) {
            return ControlFlow::Break(None);
        }
        let Some(action) = self.action(pending.id) else {
            return ControlFlow::Break(None);
        };
        // A manual connection may have started while detection or dispatch was busy.
        let can_target = pending.run_id == Some(run_id)
            || automatic_start == Some(target)
            || (action == Action::Connect && pending.run_id.is_none() && run_id.is_none());
        if !can_target || (action == Action::Connect && run_id.is_some()) {
            return ControlFlow::Break(None);
        }
        match detected {
            None => ControlFlow::Continue(()),
            Some(id) if id == pending.id => ControlFlow::Break(Some(Confirmed {
                action,
                run_id,
                sample: self.sample,
            })),
            Some(_) => ControlFlow::Break(None),
        }
    }

    fn claim(&self, pending: Pending, confirmed: Confirmed) -> Claim {
        if !self.is_current(pending) || self.action(pending.id) != Some(confirmed.action) {
            Claim::Cancel
        } else if self.sample != confirmed.sample && self.candidate.is_none() {
            Claim::Retry
        } else {
            Claim::Accept
        }
    }
}

#[derive(Clone, Copy, Default)]
struct ObservedTarget {
    epoch: u64,
    run_id: Option<Option<u64>>,
}

#[derive(Clone, Copy)]
struct Pending {
    id: Uuid,
    entry: u64,
    epoch: u64,
    run_id: Option<Option<u64>>,
}

#[derive(Clone, Copy)]
struct Confirmed {
    action: Action,
    run_id: Option<u64>,
    sample: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Claim {
    Cancel,
    Retry,
    Accept,
}

fn read_rules(path: &Path) -> io::Result<Vec<Rule>> {
    let mut bytes = Vec::new();
    std::fs::File::open(path)?
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FILE_BYTES {
        return Err(io::Error::other("network rules file is too large"));
    }
    let rules: Vec<Rule> = serde_json::from_slice(&bytes)?;
    let mut ids = HashSet::new();
    if rules.len() > MAX_RULES
        || rules.iter().any(|rule| {
            let network = &rule.network;
            network.id.is_nil()
                || !ids.insert(network.id)
                || network.label.trim().is_empty()
                || network.label.chars().count() > MAX_LABEL
                || network.label.chars().any(char::is_control)
        })
    {
        return Err(io::Error::other("invalid network rules"));
    }
    Ok(rules)
}

impl NetworkRules {
    fn new(path: Option<PathBuf>) -> Self {
        let rules = path
            .as_deref()
            .map_or_else(Vec::new, |path| match read_rules(path) {
                Ok(rules) => rules,
                Err(error) if error.kind() == io::ErrorKind::NotFound => Vec::new(),
                Err(_) => {
                    tracing::warn!("could not read local network rules");
                    Vec::new()
                }
            });
        Self {
            path,
            state: Mutex::new(Current {
                rules,
                ..Current::default()
            }),
        }
    }

    fn change(&self, edit: impl FnOnce(&Current, &mut Vec<Rule>) -> Result<()>) -> Result<View> {
        let mut current = self.state.lock().unwrap();
        let mut rules = current.rules.clone();
        edit(&current, &mut rules)?;
        if rules == current.rules {
            return Ok(current.view());
        }
        let path = self
            .path
            .as_deref()
            .ok_or_else(|| Error::Other("The local network rules folder is unavailable".into()))?;
        let json = serde_json::to_vec_pretty(&rules).expect("serializable network rules");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        kova_engine::store::write_atomic(path, &json)?;
        current.rules = rules;
        Ok(current.view())
    }
}

fn network_id(raw: &str) -> Result<Uuid> {
    if raw.len() == 36
        && let Ok(id) = Uuid::parse_str(raw)
        && !id.is_nil()
    {
        return Ok(id);
    }
    Err(Error::Other("Invalid network identifier".into()))
}

pub fn setup(app: &tauri::App, engine: &Arc<Engine>) {
    let dir = if std::env::var_os("KOVA_DATA_DIR").is_some() {
        Some(engine.paths.root.clone())
    } else {
        app.path().app_local_data_dir().ok()
    };
    app.manage(NetworkRules::new(
        dir.map(|dir| dir.join("network-rules.json")),
    ));
    tauri::async_runtime::spawn(watch(app.handle().clone(), engine.clone()));
}

async fn detect() -> Option<Network> {
    tokio::task::spawn_blocking(windows::detect)
        .await
        .ok()
        .flatten()
}

async fn watch(app: AppHandle, engine: Arc<Engine>) {
    let (send, receive) = tokio::sync::watch::channel(None);
    tokio::spawn(dispatch(app.clone(), engine.clone(), receive));
    let rules = app.state::<NetworkRules>();
    let mut last_run = None;
    loop {
        let epoch = engine.stop_epoch();
        if let Some(run_id) = engine.try_network_run_id() {
            last_run = Some((epoch, run_id));
        }
        let target = ObservedTarget {
            epoch,
            run_id: last_run.filter(|(seen, _)| *seen == epoch).map(|(_, run_id)| run_id),
        };
        let network = detect().await;
        let changed = {
            let mut state = rules.state.lock().unwrap();
            let previous = state.network.clone();
            let previous_entry = state.entry;
            let pending = state.observe(network, target);
            if state.entry != previous_entry {
                // A stable entry without a rule still supersedes any pending action.
                send.send_replace(pending);
            }
            previous != state.network
        };
        if changed {
            let _ = app.emit("network-rules-changed", ());
        }
        tokio::time::sleep(SAMPLE_PERIOD).await;
    }
}

async fn dispatch_with_retry<Confirm, Apply, T>(
    receive: &tokio::sync::watch::Receiver<Option<Pending>>,
    mut confirm: impl FnMut() -> Confirm,
    mut apply: impl FnMut(Confirmed) -> Apply,
    delay: Duration,
) -> Option<T>
where
    Confirm: Future<Output = ControlFlow<Option<Confirmed>>> + Send,
    Apply: Future<Output = ControlFlow<Option<T>>> + Send,
{
    // Leave superseding entries unread in the dispatch receiver.
    let mut superseding = receive.clone();
    for attempt in 0..CONFIRM_ATTEMPTS {
        let result = tokio::select! {
            biased;
            _ = superseding.changed() => return None,
            result = async {
                if attempt != 0 {
                    tokio::time::sleep(delay).await;
                }
                confirm().await
            } => result,
        };
        if let ControlFlow::Break(confirmed) = result {
            // Engine actions must finish once started. Only confirmation is cancellable.
            if let ControlFlow::Break(applied) = apply(confirmed?).await {
                return applied;
            }
        }
    }
    None
}

async fn dispatch(
    app: AppHandle,
    engine: Arc<Engine>,
    mut receive: tokio::sync::watch::Receiver<Option<Pending>>,
) {
    let app = &app;
    let rules = app.state::<NetworkRules>().inner();
    let engine = engine.as_ref();
    let mut automatic_start = None;
    while receive.changed().await.is_ok() {
        let Some(pending) = *receive.borrow_and_update() else {
            continue;
        };
        if let Some(id) = dispatch_with_retry(
            &receive,
            || async move {
                let (epoch, run_id) = engine.network_rule_target().await;
                if pending.epoch != epoch || engine.is_kept_disconnected() {
                    return ControlFlow::Break(None);
                }
                let detected = detect().await.map(|network| network.id);
                let target = (engine.stop_epoch(), run_id);
                let kept_disconnected = engine.is_kept_disconnected();
                rules.state.lock().unwrap().confirmation(
                    pending,
                    detected,
                    target,
                    kept_disconnected,
                    automatic_start,
                )
            },
            |confirmed| apply_confirmed(app, engine, rules, pending, confirmed),
            SAMPLE_PERIOD,
        )
        .await
        {
            automatic_start = Some((pending.epoch, Some(id)));
        }
    }
}

async fn apply_confirmed(
    app: &AppHandle,
    engine: &Engine,
    rules: &NetworkRules,
    pending: Pending,
    confirmed: Confirmed,
) -> ControlFlow<Option<u64>> {
    // The engine checks the lifecycle before invoking the claim under its run lock.
    let mut decision = Claim::Cancel;
    let claim = || {
        decision = rules.state.lock().unwrap().claim(pending, confirmed);
        decision == Claim::Accept
    };
    let result = if confirmed.action == Action::Connect {
        engine.start_for_network(pending.epoch, claim).await
    } else {
        apply(app, engine, pending.epoch, confirmed.run_id, confirmed.action, claim)
            .await
            .map(|()| None)
    };
    match result {
        Ok(_) if decision == Claim::Retry => ControlFlow::Continue(()),
        Ok(started) => ControlFlow::Break(started),
        Err(_) => {
            tracing::warn!("could not apply a network rule");
            ControlFlow::Break(None)
        }
    }
}

async fn apply(
    app: &AppHandle, engine: &Engine, epoch: u64, run_id: Option<u64>,
    action: Action, claim: impl FnOnce() -> bool,
) -> Result<()> {
    let mode = match action {
        Action::Disconnect => return engine.stop_for_network(epoch, run_id, claim).await,
        Action::Connect => unreachable!(),
        Action::Rule => Mode::Rule,
        Action::Global => Mode::Global,
        Action::Direct => Mode::Direct,
    };
    let mut claimed = false;
    let result = engine
        .set_network_routing_mode(epoch, run_id, mode, || {
            claimed = claim();
            claimed
        })
        .await;
    if claimed {
        let _ = app.emit("settings-changed", engine.settings());
        crate::refresh_ui(app);
    }
    result
}

#[tauri::command]
pub fn get_network_rules(rules: State<'_, NetworkRules>) -> View {
    rules.state.lock().unwrap().view()
}

#[tauri::command]
pub async fn save_network_rule(app: AppHandle, network_id: String, action: Action) -> Result<View> {
    let id = self::network_id(&network_id)?;
    tokio::task::spawn_blocking(move || {
        let store = app.state::<NetworkRules>();
        let existing = store.state.lock().unwrap().action(id).is_some();
        let fresh = if existing {
            None
        } else {
            windows::detect().filter(|network| network.id == id)
        };
        store.change(|current, rules| {
            if let Some(rule) = rules.iter_mut().find(|rule| rule.network.id == id) {
                rule.action = action;
                return Ok(());
            }
            let network = fresh
                .filter(|_| {
                    current
                        .network
                        .as_ref()
                        .is_some_and(|network| network.id == id)
                })
                .ok_or_else(|| Error::Other(NETWORK_UNAVAILABLE.into()))?;
            if rules.len() >= MAX_RULES {
                return Err(Error::Other("Too many network rules".into()));
            }
            rules.push(Rule { network, action });
            Ok(())
        })
    })
    .await
    .map_err(|_| Error::Other("Could not save the network rule".into()))?
}

#[tauri::command]
pub async fn remove_network_rule(app: AppHandle, network_id: String) -> Result<View> {
    let id = self::network_id(&network_id)?;
    tokio::task::spawn_blocking(move || {
        app.state::<NetworkRules>().change(|_, rules| {
            rules.retain(|rule| rule.network.id != id);
            Ok(())
        })
    })
    .await
    .map_err(|_| Error::Other("Could not remove the network rule".into()))?
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::future::{Ready, ready};

    use super::*;

    const IDLE: ObservedTarget = ObservedTarget { epoch: 0, run_id: Some(None) };
    const RUNNING: ObservedTarget = ObservedTarget { epoch: 3, run_id: Some(Some(5)) };

    fn accept_confirmation(confirmed: Confirmed) -> Ready<ControlFlow<Option<Confirmed>>> {
        ready(ControlFlow::Break(Some(confirmed)))
    }

    fn network(n: u128, kind: Kind) -> Network {
        Network {
            id: Uuid::from_u128(n),
            label: kind.label().into(),
            kind,
        }
    }

    fn sample(state: &mut Current, network: Option<Network>, actions: &mut Vec<Action>) {
        if let Some(pending) = state.observe(network, IDLE)
            && let Some(action) = state.action(pending.id)
        {
            actions.push(action);
        }
    }

    #[test]
    fn applies_once_per_stable_entry() {
        let a = network(1, Kind::Ethernet);
        let b = network(2, Kind::Wifi);
        let a_wifi = network(1, Kind::Wifi);
        let mut state = Current {
            rules: vec![
                Rule {
                    network: a.clone(),
                    action: Action::Connect,
                },
                Rule {
                    network: b.clone(),
                    action: Action::Disconnect,
                },
            ],
            ..Current::default()
        };
        let mut actions = Vec::new();
        for network in [
            Some(a.clone()),
            Some(a.clone()),
            Some(a_wifi),
            Some(b.clone()),
            None,
            Some(b.clone()),
            Some(b.clone()),
            Some(b.clone()),
            None,
            Some(b.clone()),
            Some(b),
            Some(a.clone()),
            Some(a),
        ] {
            sample(&mut state, network, &mut actions);
        }
        assert_eq!(actions, [Action::Disconnect, Action::Connect]);
    }

    #[test]
    fn an_unknown_network_counts_as_an_entry_and_edits_take_effect_next_time() {
        let a = network(1, Kind::Ethernet);
        let unknown = network(2, Kind::Wifi);
        let mut state = Current::default();
        let mut actions = Vec::new();
        sample(&mut state, Some(a.clone()), &mut actions);
        sample(&mut state, Some(a.clone()), &mut actions);
        state.rules.push(Rule {
            network: a.clone(),
            action: Action::Direct,
        });
        sample(&mut state, Some(a.clone()), &mut actions);
        assert!(actions.is_empty());
        for network in [unknown.clone(), unknown, a.clone(), a] {
            sample(&mut state, Some(network), &mut actions);
        }
        assert_eq!(actions, [Action::Direct]);
    }

    #[test]
    fn a_new_entry_invalidates_a_pending_action() {
        let a = network(1, Kind::Ethernet);
        let b = network(2, Kind::Wifi);
        let mut state = Current {
            rules: vec![
                Rule {
                    network: a.clone(),
                    action: Action::Connect,
                },
                Rule {
                    network: b.clone(),
                    action: Action::Disconnect,
                },
            ],
            ..Current::default()
        };
        let mut actions = Vec::new();
        sample(&mut state, Some(a.clone()), &mut actions);
        sample(&mut state, Some(a.clone()), &mut actions);
        sample(&mut state, Some(b.clone()), &mut actions);
        let pending = state.observe(Some(b.clone()), IDLE).unwrap();
        let ControlFlow::Break(Some(confirmed)) =
            state.confirmation(pending, Some(b.id), (0, None), false, None)
        else {
            panic!("the entry should be confirmed");
        };
        assert_eq!(state.claim(pending, confirmed), Claim::Accept);
        sample(&mut state, Some(a.clone()), &mut actions);
        assert_eq!(state.claim(pending, confirmed), Claim::Cancel);
        sample(&mut state, Some(a), &mut actions);
        assert_eq!(actions, [Action::Connect]);
        assert!(state.observe(Some(b.clone()), IDLE).is_none());
        assert!(state.observe(Some(b), IDLE).is_some());
        assert_eq!(state.claim(pending, confirmed), Claim::Cancel);
    }

    fn next_network(action: Action) -> (Current, Network) {
        let a = network(1, Kind::Ethernet);
        let b = network(2, Kind::Wifi);
        let mut state = Current {
            rules: vec![Rule { network: b.clone(), action }],
            ..Current::default()
        };
        assert!(state.observe(Some(a.clone()), IDLE).is_none());
        assert!(state.observe(Some(a), IDLE).is_none());
        (state, b)
    }

    fn pending_entry() -> (Current, Pending) {
        let (mut state, network) = next_network(Action::Disconnect);
        assert!(state.observe(Some(network.clone()), RUNNING).is_none());
        let pending = state.observe(Some(network), RUNNING).unwrap();
        (state, pending)
    }

    #[test]
    fn manual_connect_during_debounce_is_not_targeted_by_disconnect_rule() {
        let (mut state, network) = next_network(Action::Disconnect);
        assert!(state.observe(Some(network.clone()), IDLE).is_none());
        let connected = ObservedTarget { run_id: Some(Some(5)), ..IDLE };
        let pending = state.observe(Some(network), connected).unwrap();
        assert_eq!(pending.run_id, Some(None));
        assert!(matches!(
            state.confirmation(pending, Some(pending.id), (0, Some(5)), false, None),
            ControlFlow::Break(None)
        ));
    }

    #[test]
    fn manual_disconnect_during_debounce_cancels_connect_rule() {
        let (mut state, network) = next_network(Action::Connect);
        assert!(state.observe(Some(network.clone()), RUNNING).is_none());
        let disconnected = ObservedTarget { epoch: RUNNING.epoch + 1, run_id: Some(None) };
        let pending = state.observe(Some(network), disconnected).unwrap();
        assert_eq!(pending.epoch, RUNNING.epoch);
        assert_eq!(pending.run_id, RUNNING.run_id);
        assert!(matches!(
            state.confirmation(pending, Some(pending.id), (disconnected.epoch, None), false, None),
            ControlFlow::Break(None)
        ));
    }

    #[test]
    fn inconclusive_sample_preserves_manual_stop_during_debounce() {
        let (mut state, network) = next_network(Action::Connect);
        assert!(state.observe(Some(network.clone()), IDLE).is_none());
        let stopped = ObservedTarget { epoch: IDLE.epoch + 1, ..IDLE };
        assert!(state.observe(None, stopped).is_none());
        assert!(state.observe(Some(network.clone()), stopped).is_none());
        let pending = state.observe(Some(network), stopped).unwrap();
        assert_eq!(pending.epoch, IDLE.epoch);
        assert!(matches!(
            state.confirmation(pending, Some(pending.id), (stopped.epoch, None), false, None),
            ControlFlow::Break(None)
        ));
    }

    #[test]
    fn a_different_id_replaces_the_debounce_target() {
        let (mut state, candidate) = next_network(Action::Connect);
        assert!(state.observe(Some(candidate.clone()), IDLE).is_none());
        assert!(state.observe(None, IDLE).is_none());
        assert!(state.observe(Some(network(9, Kind::Wifi)), IDLE).is_none());
        let stopped = ObservedTarget { epoch: IDLE.epoch + 1, ..IDLE };
        assert!(state.observe(Some(candidate.clone()), stopped).is_none());
        let pending = state.observe(Some(candidate), stopped).unwrap();
        assert_eq!(pending.epoch, stopped.epoch);
        assert!(matches!(
            state.confirmation(pending, Some(pending.id), (stopped.epoch, None), false, None),
            ControlFlow::Break(Some(Confirmed { action: Action::Connect, .. }))
        ));
    }

    #[tokio::test]
    async fn inconclusive_confirmation_retries_the_same_entry_once() {
        let (mut state, pending) = pending_entry();
        let (_sender, receiver) = tokio::sync::watch::channel(Some(pending));
        assert!(state.observe(None, RUNNING).is_none());
        let mut detections = [None, Some(pending.id)].into_iter();
        let confirmed = dispatch_with_retry(
            &receiver,
            || ready(state.confirmation(pending, detections.next().unwrap(), (3, Some(5)), false, None)),
            accept_confirmation,
            Duration::ZERO,
        )
        .await
        .unwrap();
        assert!(detections.next().is_none());
        assert_eq!(confirmed.action, Action::Disconnect);
        assert_eq!(state.claim(pending, confirmed), Claim::Accept);
        let same = state.rules[0].network.clone();
        assert!(state.observe(Some(same.clone()), RUNNING).is_none());
        assert!(state.observe(Some(same), RUNNING).is_none());
    }

    #[tokio::test]
    async fn inconclusive_confirmation_has_a_limit_and_a_different_id_cancels() {
        let (state, pending) = pending_entry();
        let (_sender, receiver) = tokio::sync::watch::channel(Some(pending));
        for (detected, expected_attempts) in [(None, CONFIRM_ATTEMPTS), (Some(Uuid::from_u128(1)), 1)] {
            let mut attempts = 0;
            let result = dispatch_with_retry(
                &receiver,
                || {
                    attempts += 1;
                    ready(state.confirmation(pending, detected, (3, Some(5)), false, None))
                },
                accept_confirmation,
                Duration::ZERO,
            )
            .await;
            assert!(result.is_none());
            assert_eq!(attempts, expected_attempts);
        }
    }

    #[tokio::test]
    async fn a_new_entry_interrupts_the_confirmation_wait() {
        let (mut state, pending) = pending_entry();
        let (sender, mut receiver) = tokio::sync::watch::channel(Some(pending));
        let mut attempts = 0;
        let result = dispatch_with_retry(
            &receiver,
            || {
                attempts += 1;
                let result = state.confirmation(pending, None, (3, Some(5)), false, None);
                let unknown = network(9, Kind::Wifi);
                assert!(state.observe(Some(unknown.clone()), RUNNING).is_none());
                assert!(state.observe(Some(unknown), RUNNING).is_none());
                sender.send_replace(None);
                ready(result)
            },
            accept_confirmation,
            Duration::ZERO,
        )
        .await;
        assert!(result.is_none());
        assert_eq!(attempts, 1);
        assert!(receiver.has_changed().unwrap());
        assert!(receiver.borrow_and_update().is_none());
        assert!(!state.is_current(pending));
    }

    #[tokio::test]
    async fn an_inconclusive_claim_reconfirms_within_the_same_budget() {
        for (misses, observation, expected_attempts, expected_actions) in [
            (1, None, CONFIRM_ATTEMPTS, 1),
            (2, None, CONFIRM_ATTEMPTS, 0),
            (0, Some(network(9, Kind::Wifi)), 1, 0),
        ] {
            let (state, pending) = pending_entry();
            let state = RefCell::new(state);
            let (_sender, receiver) = tokio::sync::watch::channel(Some(pending));
            let mut attempts = 0;
            let mut claims = 0;
            let mut actions = 0;
            let result = dispatch_with_retry(
                &receiver,
                || {
                    attempts += 1;
                    let detected = (attempts > misses).then_some(pending.id);
                    ready(state.borrow().confirmation(pending, detected, (3, Some(5)), false, None))
                },
                |confirmed| {
                    let mut state = state.borrow_mut();
                    claims += 1;
                    if claims == 1 {
                        assert!(state.observe(observation.clone(), RUNNING).is_none());
                    }
                    ready(match state.claim(pending, confirmed) {
                        Claim::Accept => {
                            actions += 1;
                            ControlFlow::Break(Some(()))
                        }
                        Claim::Retry => ControlFlow::Continue(()),
                        Claim::Cancel => ControlFlow::Break(None),
                    })
                },
                Duration::ZERO,
            )
            .await;
            assert_eq!(attempts, expected_attempts);
            assert_eq!(actions, expected_actions);
            assert_eq!(result.is_some(), expected_actions == 1);
        }
    }

    #[tokio::test]
    async fn a_started_action_finishes_when_a_new_entry_arrives() {
        let (state, pending) = pending_entry();
        let (sender, mut receiver) = tokio::sync::watch::channel(Some(pending));
        let result = dispatch_with_retry(
            &receiver,
            || ready(state.confirmation(pending, Some(pending.id), (3, Some(5)), false, None)),
            |confirmed| {
                let sender = &sender;
                let state = &state;
                async move {
                    assert_eq!(state.claim(pending, confirmed), Claim::Accept);
                    sender.send_replace(None);
                    tokio::task::yield_now().await;
                    ControlFlow::Break(Some(()))
                }
            },
            Duration::ZERO,
        )
        .await;
        assert_eq!(result, Some(()));
        assert!(receiver.has_changed().unwrap());
        assert!(receiver.borrow_and_update().is_none());
    }

    #[tokio::test]
    async fn manual_lifecycle_changes_cancel_while_retrying() {
        let (state, pending) = pending_entry();
        let (_sender, receiver) = tokio::sync::watch::channel(Some(pending));
        let original = (3, Some(5));
        for (target, protected) in [((4, Some(5)), false), ((3, Some(6)), false), (original, true)] {
            let mut checks = [(None, original, false), (Some(pending.id), target, protected)].into_iter();
            let result = dispatch_with_retry(
                &receiver,
                || {
                    let (detected, target, protected) = checks.next().unwrap();
                    ready(state.confirmation(pending, detected, target, protected, None))
                },
                accept_confirmation,
                Duration::ZERO,
            )
            .await;
            assert!(result.is_none());
            assert!(checks.next().is_none());
        }
    }

    #[test]
    fn confirmation_uses_the_action_saved_during_detection() {
        let (mut state, pending) = pending_entry();
        state.rules[0].action = Action::Direct;
        let ControlFlow::Break(Some(confirmed)) = state.confirmation(
            pending, Some(pending.id), (3, Some(5)), false, None,
        ) else {
            panic!("the edited rule should be confirmed");
        };
        assert_eq!(confirmed.action, Action::Direct);
        assert_eq!(state.claim(pending, confirmed), Claim::Accept);
        state.rules[0].action = Action::Global;
        assert_eq!(state.claim(pending, confirmed), Claim::Cancel);
        state.rules.clear();
        assert!(matches!(
            state.confirmation(pending, Some(pending.id), (3, Some(5)), false, None),
            ControlFlow::Break(None)
        ));
    }

    #[tokio::test]
    async fn sampling_replaces_queued_entries_while_a_rule_is_busy() {
        let a = network(1, Kind::Ethernet);
        let b = network(2, Kind::Wifi);
        let unknown = network(3, Kind::Wifi);
        let mut state = Current {
            rules: vec![
                Rule { network: a.clone(), action: Action::Connect },
                Rule { network: b.clone(), action: Action::Disconnect },
            ],
            ..Current::default()
        };
        let (sender, mut receiver) = tokio::sync::watch::channel(None);
        let mut enter = |next: Network| {
            assert!(state.observe(Some(next.clone()), IDLE).is_none());
            let previous_entry = state.entry;
            let pending = state.observe(Some(next), IDLE);
            if state.entry != previous_entry {
                sender.send_replace(pending);
            }
            pending
        };
        assert!(enter(a.clone()).is_none());
        let obsolete = enter(b).unwrap();
        let latest = enter(a).unwrap();
        // Dispatch has yet to finish the previous action. It receives only the
        // latest stable entry when it becomes ready, never the departed network.
        receiver.changed().await.unwrap();
        assert_eq!(receiver.borrow_and_update().unwrap().entry, latest.entry);
        assert!(enter(unknown).is_none());
        assert!(!state.is_current(obsolete));
        assert!(!state.is_current(latest));
    }

    #[test]
    fn rules_persist_and_the_view_exposes_the_network_contract() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("network-rules.json");
        let store = NetworkRules::new(Some(path.clone()));
        let network = network(1, Kind::Wifi);
        store
            .change(|_, rules| {
                rules.push(Rule {
                    network: network.clone(),
                    action: Action::Rule,
                });
                Ok(())
            })
            .unwrap();
        store
            .change(|_, rules| {
                rules[0].action = Action::Global;
                Ok(())
            })
            .unwrap();
        let reopened = NetworkRules::new(Some(path));
        let view = serde_json::to_value(reopened.state.lock().unwrap().view()).unwrap();
        assert_eq!(
            view,
            serde_json::json!({
                "current": null,
                "rules": [{"id": network.id.to_string(), "label": "Wi-Fi", "kind": "wifi", "action": "global"}]
            })
        );
    }
}

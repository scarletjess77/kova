//! The engine: owns settings and profiles, starts and supervises cores, and publishes
//! live events (status, traffic, logs) for the UI.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use kova_core::compat::{self, CoreKind, CorePreference, Plan};
use kova_core::gen_mihomo::{self, Bridges};
use kova_core::gen_xray::{self, Selection};
use kova_core::model::Node;
use kova_core::options::{AUTO, FALLBACK, Mode, PROXY, Rule, RuleKind, RuntimeOptions, SmartRuntime};
use kova_core::subscription::{self, Format};
use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, broadcast, watch};
use tokio::task::JoinHandle;

use crate::cores::{self, CoreStatus};
use crate::mihomo_api::{ConnectionsSnapshot, Mihomo, ProxyGroup, ProxyInfo, ProxySnapshot, Rerouted};
use crate::process::{CoreProcess, LineSink, check_config};
use crate::service::CoreState;
use crate::store::{Paths, Profile, ProfileIndex, Settings, Source, now};
use crate::{Error, Result, fetch, sysproxy};

mod drain;
mod history;
pub mod lookup;
mod ready;
mod switching;
mod udp;

pub use history::{TrafficExhaustionEstimate, TrafficHistoryDay, TrafficHistoryProgram, TrafficHistoryReport};

#[derive(Debug, Clone, Serialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum Event {
    Status(Status),
    Traffic { up: u64, down: u64, up_total: u64, down_total: u64 },
    Log { source: String, level: String, message: String },
    Memory { bytes: u64 },
    Profiles { #[serde(skip_serializing_if = "Option::is_none")] changed_id: Option<String> },
    /// A routing-data update succeeded or failed (see [`Engine::geodata_info`]).
    Geodata,
    Delays { delays: HashMap<String, Option<u32>> },
    #[serde(rename = "node_speed")]
    NodeSpeed { run_id: String, index: usize, result: crate::NodeSpeed },
    /// Smart routing learned a site.
    Learned { domain: String, route: kova_core::smart::Route, reason: String },
    /// Smart routing suggests an exception to a rule the user owns.
    Suggested { domain: String, route: kova_core::smart::Route, rule: String, origin: kova_core::smart::Origin },
    /// Something the user should hear about once, in plain words.
    Notice { text: String },
}

#[derive(Debug, Serialize)]
pub struct SpeedBatch {
    pub cancelled: bool,
    pub results: Vec<crate::NodeSpeed>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Status {
    pub running: bool,
    pub busy: bool,
    pub core: Option<CoreKind>,
    pub sidecar: bool,
    /// Unix seconds the connection started.
    pub since: Option<i64>,
    /// Identity of the Mihomo run that can serve live connection snapshots.
    pub connection_run_id: Option<u64>,
    pub error: Option<String>,
    pub mixed_port: u16,
    pub bridged: Vec<String>,
    pub dropped: Vec<(String, String)>,
    /// TUN was requested and is actually running.
    pub tun_active: bool,
    /// The running listener still owns the system proxy.
    pub system_proxy_active: bool,
    /// Something the user should know that didn't stop the connection.
    pub warning: Option<String>,
    /// Disconnected (`running` is false), but the core stays for this many connections
    /// that go direct; see [`Engine::disconnect`].
    pub draining: Option<usize>,
}

#[derive(Debug, Default, Serialize)]
pub struct LiveConnectionsSnapshot {
    pub run_id: Option<u64>,
    /// Process names with a built-in Direct rule ahead of the user’s rules.
    pub protected_programs: Vec<String>,
    #[serde(flatten)]
    pub snapshot: ConnectionsSnapshot,
}

/// A node as the UI lists it, available without a running core.
#[derive(Debug, Clone, Serialize)]
pub struct NodeView {
    pub name: String,
    pub protocol: String,
    pub transport: String,
    pub server: String,
    pub port: u16,
    pub mihomo: bool,
    pub xray: bool,
    /// Eligible for an isolated download under the profile and visibility settings.
    pub speed_test: bool,
    pub link: Option<String>,
}

impl NodeView {
    fn of(n: &Node, speed_test: bool) -> Self {
        Self {
            name: n.name.clone(),
            protocol: n.protocol_label(),
            transport: n.transport_label(),
            server: n.server.clone(),
            port: n.port,
            mihomo: compat::supports(CoreKind::Mihomo, n),
            xray: compat::supports(CoreKind::Xray, n),
            speed_test,
            link: kova_core::links::to_link(n),
        }
    }
}

/// The profile id that stands for every profile's servers in one list (all but those in
/// `Settings::combined_skip`). Each profile still works on its own too.
pub const COMBINED: &str = "combined";

/// Editable profile fields; `None` leaves a field as it is.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProfilePatch {
    pub name: Option<String>,
    pub core: Option<CorePreference>,
    pub url: Option<String>,
    pub backup_urls: Option<Vec<String>>,
    pub user_agent: Option<String>,
    pub update_hours: Option<u32>,
    pub via_proxy: Option<bool>,
    pub headers: Option<Vec<crate::store::Header>>,
}

#[derive(Clone, Copy, PartialEq)]
enum Purpose {
    Main,
    /// A short-lived instance on spare ports used only to measure latency.
    Tester,
}

/// The core that owns the ports: a child process, or Mihomo inside the Kova service.
/// One exists per connection, so the size difference between the two doesn't matter.
#[allow(clippy::large_enum_variant)]
enum Front {
    Local(CoreProcess),
    Service(crate::service::RemoteCore),
}

impl Front {
    async fn state(&mut self) -> CoreState {
        match self {
            Front::Local(p) => p.exited().map_or(CoreState::Running, CoreState::Stopped),
            Front::Service(s) => s.state().await,
        }
    }

    fn last_error(&self) -> String {
        match self {
            Front::Local(p) => p.last_error(),
            Front::Service(s) => s.last_error(),
        }
    }

    async fn stop(self) {
        match self {
            Front::Local(p) => p.stop().await,
            Front::Service(s) => s.stop().await,
        }
    }
}

/// How `localize_providers` gets the providers' lists.
#[derive(Clone, Copy)]
enum ProviderRoute {
    /// For a connect: the profile's way (see `fetch_subscription_as`).
    Connect { via_proxy: bool },
    /// For comparing an update with the running connection: only directly, as the connect
    /// that would follow does, so a name that leads to this computer is refused where the
    /// request is made (through the proxy Mihomo looks the name up, past that check).
    Compare,
}

/// A profile with more providers than this is not compared after a subscription update:
/// the update counts as a change. A connect has no limit.
const COMPARED_PROVIDERS: usize = 64;

/// A folder that goes when this does, also when the work using it is dropped half way.
struct RemoveOnDrop(PathBuf);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Remove scratch folders left behind when Kova was killed. They hold server keys.
fn remove_stale_scratch(runtime: &Path, prefix: &str) {
    for e in std::fs::read_dir(runtime).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.starts_with(prefix) && name.ends_with(".tmp") && e.file_type().is_ok_and(|t| t.is_dir()) {
            drop(RemoveOnDrop(e.path()));
        }
    }
}

/// A Clash config as Mihomo gets it from a profile: the document and its providers'
/// server lists, written out again so comments and layout don't count.
#[derive(Clone, PartialEq)]
struct ClashContent {
    config: String,
    providers: Vec<(String, String)>,
}

impl ClashContent {
    /// `config` and `providers` as [`Engine::localize_providers`] returns them.
    fn of(config: &str, providers: &[(String, String)]) -> Self {
        Self { config: gen_mihomo::canonical_yaml(config), providers: providers.iter().map(|(name, text)| (name.clone(), gen_mihomo::canonical_yaml(text))).collect() }
    }
}

/// The active profile as an update left it, with what loading it into the running core
/// needs.
struct Fresh {
    body: String,
    nodes: Vec<Node>,
    /// For a Clash config: it with its providers read from `files`, as
    /// [`Engine::localize_providers`] returns them. Empty otherwise.
    localized: String,
    files: Vec<(String, String)>,
}

/// What [`Engine::content_changed`] found.
enum Content {
    Same,
    /// Changed, and everything the cores would be given is here.
    Changed(Box<Fresh>),
    /// Counts as changed, and only a reconnect can bring it in.
    Reconnect,
}

/// What the config of a running Mihomo was made from, to make a changed one that it can
/// load without a restart (see [`Engine::reload_live`]).
#[derive(Clone)]
struct Live {
    /// The settings the running config stands for.
    settings: RuntimeOptions,
    /// Those with what this run added (ports, bridges, TUN's exceptions): what the
    /// config was written with.
    opts: RuntimeOptions,
    profile: Profile,
    /// The profile's content it was made from.
    body: String,
    /// See [`Fresh::localized`] and [`Fresh::files`].
    localized: String,
    files: Vec<(String, String)>,
    /// How the servers were to be run, and how they are (a helper core missing here
    /// leaves its servers out).
    planned: Plan,
    plan: Plan,
    /// Local ports of the helper cores' servers.
    bridges: Bridges,
    /// The config Mihomo runs, as Kova wrote it.
    config: String,
    /// It was prepared for a Mihomo with more rights than the user has.
    sanitize: bool,
    /// Mihomo's folder, when it is a process of Kova's own.
    home: PathBuf,
    /// Smart routing's task, which holds the rules it was started with.
    learner: Option<tokio::task::AbortHandle>,
}

#[cfg(test)]
impl Content {
    fn changed(&self) -> bool {
        !matches!(self, Content::Same)
    }
}

/// What a live reload brings into the running core.
enum Update {
    /// The settings that shape rules and groups; the profile is as it was.
    Settings,
    /// A changed profile, compared with the connection `run`.
    Profile { run: u64, fresh: Box<Fresh> },
}

/// Both generators fall back to direct routing without an outbound. Check the
/// final plan, including servers lost to missing helpers during launch or reload.
fn require_usable_server(nodes: &[Node], plan: &Plan) -> Result<()> {
    // Planning records one drop per excluded node. Native Clash configs with
    // provider-only groups bypass generated server lists entirely.
    if plan.dropped.len() < nodes.len() {
        return Ok(());
    }
    let reason = plan.dropped.first().map_or("the profile has no inline servers", |(_, reason)| reason.as_str());
    Err(Error::Config(format!("No usable servers for {}. First reason: {reason}", plan.front.label())))
}

/// The Mihomo config for a profile: its own Clash config (`body`, with providers already
/// localized) or one made from its servers. `sanitize`: for a Mihomo with more rights
/// than the user, which gets the care the Kova service gives every config.
fn mihomo_config(format: Format, body: &str, nodes: &[Node], plan: &Plan, bridges: &Bridges, opts: &RuntimeOptions, sanitize: bool) -> Result<String> {
    let yaml = if format == Format::Clash {
        gen_mihomo::merge_clash(body, opts).map_err(|e| Error::Config(e.to_string()))?
    } else {
        require_usable_server(nodes, plan)?;
        gen_mihomo::from_nodes(nodes, plan, bridges, opts)
    };
    if sanitize { gen_mihomo::sanitize_for_service(&yaml).map_err(|e| Error::Config(e.to_string())) } else { Ok(yaml) }
}

#[cfg(any(windows, test))]
fn mihomo_fake_ip_enabled(config: &str) -> bool {
    use serde_yaml_ng::Value;

    let Ok(config) = serde_yaml_ng::from_str::<Value>(config) else {
        return false;
    };
    config.get("dns").is_some_and(|dns| {
        dns.get("enable").and_then(Value::as_bool) == Some(true)
            && dns.get("enhanced-mode").and_then(Value::as_str) == Some("fake-ip")
    })
}

/// A parsed local profile waiting for a decision on its certificate authorities.
pub struct ProfileConsent {
    profile: Profile,
    body: String,
    stripped: String,
    authorities: usize,
}

impl ProfileConsent {
    pub fn authorities(&self) -> usize {
        self.authorities
    }

    pub fn name(&self) -> &str {
        &self.profile.name
    }
}

pub enum ProfileImport {
    Added(Profile),
    NeedsConsent(ProfileConsent),
}

/// A local config belongs to the user. The combined list is assembled from other profiles.
fn is_own(profile: &Profile) -> bool {
    profile.id != COMBINED && matches!(profile.source, Source::Local)
}

fn xray_authority_format(format: Format) -> bool {
    matches!(format, Format::Xray | Format::Links)
}

fn nodes_for_profile(body: &str, approved_xray_authorities: bool) -> Result<Vec<Node>> {
    let parsed = subscription::parse(body)?;
    if !approved_xray_authorities
        && let Some((_, stripped)) = subscription::without_xray_certificate_authorities(body, parsed.format)
    {
        // Choose cores for the nodes that will actually run.
        return Ok(subscription::parse(&stripped)?.nodes);
    }
    Ok(parsed.nodes)
}

/// The servers called `names`, to tell whether a helper core still gets the same ones.
fn named<'a>(nodes: &'a [Node], names: &[String]) -> Vec<&'a Node> {
    let mut out: Vec<&Node> = nodes.iter().filter(|n| names.contains(&n.name)).collect();
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Carry the first matching rule's presentation fields over to a replacement.
fn remove_replaced_rules(rules: &mut Vec<Rule>, replacement: &mut Rule) {
    let matches = |r: &Rule| r.kind == replacement.kind && r.value == replacement.value;
    if let Some(first) = rules.iter().find(|r| matches(r)) {
        replacement.note.clone_from(&first.note);
        replacement.group.clone_from(&first.group);
    }
    rules.retain(|r| !matches(r));
}

/// The whole-settings save `new`, prepared from `before`, for settings that are `now`:
/// only what it changes goes in.
fn rebased(before: &Settings, new: Settings, now: Settings) -> Settings {
    use serde_json::Value;
    fn take(before: &Value, new: &Value, into: &mut Value) {
        let (Some(new), Some(into)) = (new.as_object(), into.as_object_mut()) else { return };
        for (k, v) in new {
            if before.get(k) == Some(v) {
                continue;
            }
            match into.get_mut(k).filter(|_| k == "core") {
                Some(core) => take(&before[k.as_str()], v, core),
                None => {
                    into.insert(k.clone(), v.clone());
                }
            }
        }
    }
    let value = |s: &Settings| serde_json::to_value(s).expect("settings are plain data");
    let mut out = value(&now);
    take(&value(before), &value(&new), &mut out);
    serde_json::from_value(out).unwrap_or(new)
}

/// Why settings that name routing lists the data doesn't have can't be used.
fn missing_lists(missing: &[String]) -> String {
    let hint = if missing.iter().any(|m| m.contains("ru-blocked")) {
        "The \"Only blocked sites\" preset needs the runetfreedom lists: choose them in Settings, Routing data"
    } else {
        "Update the routing data in Settings or turn off the preset that needs it"
    };
    format!("The routing data has no {}. {hint}", missing.join(", "))
}

/// Android needs Mihomo for its VPN interface. Xray-only profiles run as Automatic,
/// with Xray available to bridge individual servers.
fn effective_core(preference: CorePreference) -> CorePreference {
    if cfg!(target_os = "android") && preference == CorePreference::Xray {
        CorePreference::Auto
    } else {
        preference
    }
}

/// Whether Mihomo is given the profile's own config, not one made from its servers.
fn runs_clash_config(profile: &Profile) -> bool {
    profile.format == Format::Clash && effective_core(profile.core) != CorePreference::Xray
}

/// Check edits and restored profiles alike. Compare the addresses as HTTP requests:
/// fragments are never sent, and URL parsing normalizes hosts and default ports.
pub(crate) fn subscription_addresses(primary: &str, backups: &[String]) -> Result<Vec<reqwest::Url>> {
    if backups.len() > 3 {
        return Err(Error::Other("Use up to 3 backup addresses".into()));
    }
    let mut addresses: Vec<reqwest::Url> = Vec::with_capacity(1 + backups.len());
    for text in std::iter::once(primary).chain(backups.iter().map(String::as_str)) {
        if text.len() > 8192 {
            return Err(Error::Other("Subscription addresses must be at most 8192 bytes each".into()));
        }
        let text = text.trim();
        let invalid = || Error::Other("Enter a valid HTTP or HTTPS subscription address".into());
        let mut address = reqwest::Url::parse(text).map_err(|_| invalid())?;
        if !matches!(address.scheme(), "http" | "https") || !address.has_host()
            || !text.split_once("://").is_some_and(|(scheme, rest)| scheme.eq_ignore_ascii_case(address.scheme()) && !rest.starts_with('/'))
            || text.contains(|c: char| c.is_whitespace() || c.is_control() || c == '\\')
        {
            return Err(invalid());
        }
        address.set_fragment(None);
        if addresses.contains(&address) {
            return Err(Error::Other("Subscription addresses must be different".into()));
        }
        if address.scheme() == "http" && addresses.first().is_some_and(|a| a.scheme() == "https") {
            return Err(Error::Other("Use HTTPS backup addresses for an HTTPS subscription".into()));
        }
        addresses.push(address);
    }
    Ok(addresses)
}

/// Called for the first request and every redirect, with a normalized absolute URL.
/// A redirect can upgrade an HTTP address, but cannot go back to HTTP afterwards.
fn subscription_guard(ticket: &Weak<()>) -> impl Fn(&str) -> bool + Sync {
    use std::sync::atomic::{AtomicBool, Ordering};
    let secure = AtomicBool::new(false);
    move |next| {
        if ticket.strong_count() == 0 {
            return false;
        }
        if next.starts_with("https://") {
            secure.store(true, Ordering::Relaxed);
            true
        } else {
            !secure.load(Ordering::Relaxed)
        }
    }
}

/// Preserve the original parser and trust stripping for single-address profiles.
/// With alternatives, skip unusable responses and keep trying.
fn parse_update(mut sub: fetch::Subscription, fallback: Option<(CorePreference, &str, &Path)>) -> Result<(fetch::Subscription, subscription::Parsed)> {
    let mut parsed = subscription::parse(&sub.body)?;
    if let Some((_, stripped)) = subscription::without_xray_certificate_authorities(&sub.body, parsed.format) {
        sub.body = stripped;
        if fallback.is_some() {
            parsed = subscription::parse(&sub.body)?;
        }
    }
    let Some((core, primary, cores_dir)) = fallback else { return Ok((sub, parsed)) };
    let core = effective_core(core);
    if parsed.format == Format::Clash {
        // The node parser alone doesn't check the whole YAML document. Exercise
        // the same merge and sanitization without user rules, files or downloads.
        let opts = RuntimeOptions {
            secret: "validation-only-0000".into(),
            presets: Vec::new(),
            apply_rules_to_clash_profiles: false,
            without_geodata: true,
            ..Default::default()
        };
        gen_mihomo::merge_clash(&sub.body, &opts)
            .and_then(|merged| gen_mihomo::sanitize_for_service(&merged))
            .map_err(|e| Error::Config(e.to_string()))?;
    }
    if has_update_server(&parsed.nodes, core, cores_dir)
        || (parsed.format == Format::Clash && core != CorePreference::Xray && has_subscription_provider(&sub.body, primary))
    {
        return Ok((sub, parsed));
    }
    Err(subscription::ParseError::Empty.into())
}

/// Only helpers that launch can actually use count towards a fallback.
/// The front core can be installed separately. Shoes installs on demand,
/// whereas launch drops Xray bridges if the sidecar is missing.
fn has_update_server(nodes: &[Node], core: CorePreference, cores_dir: &Path) -> bool {
    let plan = compat::plan(nodes, core);
    let mut skipped: std::collections::HashSet<_> = plan.dropped.iter().map(|(name, _)| name).collect();
    if plan.needs_sidecar() && !cores::binary_path(cores_dir, CoreKind::Xray).is_file() {
        skipped.extend(&plan.bridged);
    }
    if !plan.shoes.is_empty() && !cores::available(CoreKind::Shoes) && !cores::binary_path(cores_dir, CoreKind::Shoes).is_file() {
        skipped.extend(&plan.shoes);
    }
    let mut usable = false;
    for node in nodes {
        if skipped.contains(&node.name) {
            continue;
        }
        let endpoint = !node.server.trim().is_empty() && node.port != 0;
        // Xray loads every generated outbound, even if a different server
        // is selected. One invalid raw entry can prevent the whole core starting.
        if let kova_core::model::Protocol::XrayOutbound { kind, raw } = &node.protocol {
            let valid = match kind.as_str() {
                "masque" => valid_masque_endpoint(&raw["settings"], node),
                "vless" | "vmess" | "trojan" | "shadowsocks" | "socks" | "http" | "wireguard" | "hysteria" => endpoint,
                _ => false,
            };
            if !valid {
                return false;
            }
        }
        usable |= endpoint;
    }
    usable
}

/// The generic Xray parser also reads servers[0] and vnext[0]. MASQUE needs
/// the endpoint directly in settings, matching the server used for routing.
fn valid_masque_endpoint(settings: &serde_json::Value, node: &Node) -> bool {
    use kova_core::lookup::{Query, authority};

    let Some(address) = settings["address"].as_str() else { return false };
    let port = &settings["port"];
    let port = port.as_u64().and_then(|n| u16::try_from(n).ok()).or_else(|| port.as_str()?.parse().ok());
    if node.port == 0 || port != Some(node.port) || address != node.server || address.trim() != address {
        return false;
    }
    if let Some(ip) = address.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        return ip.parse::<std::net::Ipv6Addr>().is_ok();
    }
    matches!(Query::parse(&authority(address, node.port)), Some(Query::Address { .. }))
}

/// A Clash subscription can consist entirely of providers. Inspect their definitions
/// without fetching them or giving the backup host any provider permissions.
fn has_subscription_provider(body: &str, primary: &str) -> bool {
    if gen_mihomo::http_providers(body).iter().any(|(_, url)| provider_allowed(url, Some(primary))) {
        return true;
    }
    let Ok(doc) = serde_yaml_ng::from_str::<serde_json::Value>(body) else { return false };
    let Some(providers) = doc["proxy-providers"].as_object() else { return false };
    providers.values().any(|provider| {
        provider["type"] == "inline" && provider["payload"].as_array().is_some_and(|items| {
            items.iter().any(|item| kova_core::clash::from_clash(item).is_ok_and(|node| !node.server.is_empty() && node.port != 0))
        })
    })
}

/// Seconds the background updater waits after `failures` failed updates in a row: 15
/// minutes, doubling, never more than 6 hours or the profile's own interval.
fn update_retry_delay(failures: u32, update_hours: u32) -> i64 {
    let longest = (i64::from(update_hours) * 3600).min(6 * 3600);
    (900i64 << failures.saturating_sub(1).min(5)).min(longest)
}

struct Running {
    /// Tells this connection from a later one (see `spawn_watchdog`).
    id: u64,
    front: Front,
    front_kind: CoreKind,
    sidecar: Option<CoreProcess>,
    /// Shoes, for the servers only it runs (NaiveProxy).
    shoes: Option<CoreProcess>,
    /// The process bypasses written to this run’s Mihomo config.
    protected_programs: Vec<String>,
    tasks: Vec<JoinHandle<()>>,
    api: Option<Mihomo>,
    nodes: Vec<Node>,
    /// Set when Mihomo runs the profile's own config; with `nodes`, what this connection
    /// took from the profile (see `Engine::reload_if_changed`).
    clash: Option<ClashContent>,
    /// Set when the core can take a changed config without a restart.
    live: Option<Box<Live>>,
    /// What looking up a route needs to know of Mihomo (see [`Engine::route_of`]).
    known: lookup::Known,
    metrics_port: u16,
    /// The group `GLOBAL` should point at in Global mode.
    main_group: String,
    /// Authenticated probe listener, including on runs without live reload.
    stall: Option<switching::Listeners>,
    tun_active: bool,
    warning: Option<String>,
    /// Kova's end of the tunnel the connect looked through (see [`ready`]), kept while
    /// the core runs.
    probe: Option<Arc<ready::Probe>>,
    /// The routing data the cores were started with (see [`Engine::update_geodata`]).
    geodata: crate::geodata::Installed,
    /// The core ended while the connect waited for it to carry traffic: the connection
    /// is a dropped one before it is reported, which the watchdog is about to see.
    ended: bool,
    /// The service gave no word of its core when that wait was over: it may run, or the
    /// watchdog may be about to take the connection down as dropped.
    unheard: bool,
}

impl Running {
    async fn shutdown(self) {
        for t in &self.tasks {
            t.abort();
        }
        self.front.stop().await;
        if let Some(s) = self.sidecar {
            s.stop().await;
        }
        if let Some(s) = self.shoes {
            s.stop().await;
        }
    }

    /// Why a local process of this connection ended, if one did; and the service's core,
    /// which is asked without the `run` lock, as that can take seconds and everything
    /// else waits on it.
    fn look(&mut self) -> (Option<String>, Option<crate::service::RemoteCore>) {
        let local = match &mut self.front {
            Front::Local(p) => p.exited(),
            Front::Service(_) => None,
        };
        let local = local.or_else(|| self.sidecar.as_mut().and_then(|s| s.exited())).or_else(|| self.shoes.as_mut().and_then(|s| s.exited()));
        let remote = match &self.front {
            Front::Service(s) => Some(s.clone()),
            Front::Local(_) => None,
        };
        (local, remote)
    }
}

/// A routing-data update that failed.
#[derive(Clone)]
struct GeodataFailure {
    source: kova_core::options::GeoSource,
    /// Unix seconds.
    at: i64,
    /// How many more downloads connections may start for it (see `Engine::retry_geodata`).
    tries: u8,
}

/// The downloads a failed routing-data update gets through connections, those cut off
/// included: a link that keeps dropping must not download the data for ever.
const GEODATA_TRIES: u8 = 3;
/// How long a connection stays up before it tries one, so one that drops at once uses
/// none; also how long until it looks again when it can't try yet.
const GEODATA_SETTLE: Duration = Duration::from_secs(10);

/// While it lives, connections and UDP tests cannot start (see [`Engine::keep_disconnected`]).
#[must_use]
pub struct KeptDisconnected<'a>(&'a std::sync::atomic::AtomicUsize);

impl Drop for KeptDisconnected<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

pub struct Engine {
    pub paths: Paths,
    settings: RwLock<Settings>,
    profiles: RwLock<ProfileIndex>,
    history: Arc<history::History>,
    run: Mutex<Option<Running>>,
    /// The core a disconnect left for the direct connections; `run` is empty meanwhile.
    draining: std::sync::Mutex<Option<drain::Draining>>,
    status: RwLock<Status>,
    delays: RwLock<HashMap<String, Option<u32>>>,
    /// Set when the main Mihomo reports that TUN failed to start.
    tun_error: RwLock<Option<String>>,
    /// Routing-data updates run one at a time (background refresh, Update now, source
    /// change); they write the same files.
    geodata_lock: Mutex<()>,
    /// Sites smart routing learned.
    smart: Arc<crate::smart::Smart>,
    /// The connections Kova opened to ask about routes (see [`lookup`]).
    asked: lookup::Asked,
    /// Addresses are asked about one at a time.
    asking: Mutex<()>,
    /// Android: the VPN interface the system opened for Kova. Mihomo reads and writes
    /// it directly; it stays open across core restarts and is closed on disconnect.
    tun_fd: std::sync::Mutex<Option<i32>>,
    /// Background checks never queue behind one another.
    node_checks: Mutex<switching::History>,
    /// Route changes can overlap as before. A background probe needs exclusive
    /// access, and yields immediately to a pending change.
    selecting: tokio::sync::RwLock<()>,
    node_revision: watch::Sender<u64>,
    /// The screen is off (Android): background checks run less often.
    quiet: std::sync::atomic::AtomicBool,
    /// Android: the phone is on mobile data rather than Wi-Fi (see `mobile_server`).
    on_mobile: std::sync::atomic::AtomicBool,
    /// Main group choice before the mobile override, scoped to this core run.
    wifi_choice: std::sync::Mutex<Option<(u64, String, String)>>,
    /// A restart after the network came back is under way.
    network_restarting: std::sync::atomic::AtomicBool,
    /// The last routing-data update, when it failed: the background updater waits an
    /// hour before trying again (see `geodata_due`).
    geodata_failed: std::sync::Mutex<Option<GeodataFailure>>,
    /// [`GEODATA_SETTLE`] in milliseconds; tests shorten it.
    geodata_settle_ms: std::sync::atomic::AtomicU64,
    /// Only the latest download of an unedited profile may finish. The map holds the
    /// sole strong reference, replaced or removed under the profiles lock.
    pending_updates: std::sync::Mutex<HashMap<String, Arc<()>>>,
    /// Subscription updates that failed, by profile id: how many in a row and when
    /// (unix seconds) the last one did (see `profiles_due`).
    update_failures: std::sync::Mutex<HashMap<String, (u32, i64)>>,
    /// Numbers latency tests, so a newer one replaces an older one still running.
    delay_run: std::sync::atomic::AtomicU64,
    speed_runs: std::sync::Mutex<udp::SpeedRuns>,
    udp_test: Arc<Mutex<()>>,
    udp_interrupt: watch::Sender<udp::Interruption>,
    /// Android VPN activation interrupts HTTPS checks but allows ongoing UDP tests.
    tcp_interrupt: watch::Sender<()>,
    /// Android: the DNS servers of the network the phone is on (see `set_network_dns`).
    network_dns: std::sync::RwLock<Vec<String>>,
    /// The kill switch is holding: the connection dropped and the system proxy stays on
    /// until it is back or the user disconnects.
    holding: std::sync::atomic::AtomicBool,
    /// The hold is from a connection that had TUN: it comes back with TUN or not at all.
    held_tun: std::sync::atomic::AtomicBool,
    /// The id of the connection brought back for such a hold, 0 if none: TUN failing there,
    /// which Mihomo may say only after it answers, takes it down again.
    strict_run: std::sync::atomic::AtomicU64,
    /// How many such connections in a row lost TUN that way.
    tun_losses: std::sync::atomic::AtomicUsize,
    /// Numbers the drops, so a newer one's reconnects replace an older one's.
    drops: std::sync::atomic::AtomicU64,
    /// Counts disconnects (`stop`). A connect or reconnect in progress watches it and
    /// gives up when it changes, so Disconnect never waits for one to finish (see
    /// `start_with`).
    stops: watch::Sender<u64>,
    /// How many [`KeptDisconnected`] live.
    kept_down: std::sync::atomic::AtomicUsize,
    /// A launch asked the Kova service to start Mihomo; set before the request goes out,
    /// so a cancelled start knows to undo it.
    service_started: std::sync::atomic::AtomicBool,
    /// How many milliseconds a connect waits for Mihomo to carry traffic (see [`ready`]).
    ready_wait_ms: std::sync::atomic::AtomicU64,
    events: broadcast::Sender<Event>,
    me: Weak<Engine>,
}

fn next_run_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

fn free_port() -> Result<u16> {
    std::net::TcpListener::bind("127.0.0.1:0")
        .and_then(|l| l.local_addr())
        .map(|a| a.port())
        .map_err(|e| Error::Other(format!("Could not find a free local port ({e}). Security software may be blocking Kova")))
}

// Binding to port zero twice can return the same port after the first socket
// closes. Every core and helper in one launch must get its own listener.
fn launch_port(chosen: &mut std::collections::HashSet<u16>) -> Result<u16> {
    for _ in 0..32 {
        let port = free_port()?;
        if chosen.insert(port) {
            return Ok(port);
        }
    }
    Err(Error::Other("Could not find a distinct free local port".into()))
}

fn saved_server(settings: &Settings, profile: &str) -> Option<String> {
    settings.selections.get(&format!("{profile}/{PROXY}")).cloned().or_else(|| {
        // Backups predating per-profile choices may only have the active Xray choice.
        settings.xray_selection.clone().filter(|_| settings.active_profile.as_deref() == Some(profile))
    })
}

/// How old the routing data files are (the older of the two), `None` if one is missing.
fn geodata_age(dir: &Path, now: i64) -> Option<i64> {
    let mut oldest = 0;
    for f in crate::geodata::FILES {
        let modified = std::fs::metadata(dir.join(f)).ok()?.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
        oldest = oldest.max(now - modified.as_secs() as i64);
    }
    Some(oldest)
}

/// Whether the routing data should be fetched. Without a marker (the files that came with
/// Xray, never updated by Kova) the default source is judged by the age of the files, so
/// it is refreshed too; any other source is wanted at once. Missing files are always due.
/// After a failure (`failed`, the time it happened) nothing is tried for an hour.
fn geodata_due_at(source: &kova_core::options::GeoSource, marker: Option<&crate::geodata::Marker>, age: Option<i64>, now: i64, failed: i64) -> bool {
    if failed != 0 && now - failed < 3600 {
        return false;
    }
    let max_age = crate::geodata::max_age(source);
    match marker {
        None => *source != kova_core::options::GeoSource::Default || age.is_none_or(|a| a > max_age),
        Some(m) => age.is_none() || m.source != source.id() || now - m.updated_at > max_age,
    }
}

/// The routing data a core started now with `opts` loads. To be noted before the core can
/// read the files, so that data put in place meanwhile counts as not loaded.
fn geodata_loaded(cores_dir: &Path, opts: &RuntimeOptions) -> crate::geodata::Installed {
    if opts.without_geodata { Default::default() } else { crate::geodata::installed(cores_dir) }
}

/// The programs Kova runs as cores: all that ending leftovers, or the cores on a forced
/// exit, may signal.
fn core_bins(paths: &Paths) -> Vec<PathBuf> {
    #[cfg_attr(not(target_os = "linux"), allow(unused_mut))]
    let mut bins: Vec<PathBuf> = [CoreKind::Mihomo, CoreKind::Xray, CoreKind::Shoes].iter().map(|c| cores::binary_path(&paths.cores_dir(), *c)).collect();
    #[cfg(target_os = "linux")]
    bins.push(crate::tun_linux::mihomo_path());
    bins
}

/// Aborts a task when dropped, so a connect that is cancelled doesn't leave it running.
struct AbortOnDrop(Option<tokio::task::AbortHandle>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(h) = self.0.take() {
            h.abort();
        }
    }
}

/// A connect that was asked for TUN and can't have it, for `why`. It goes on without TUN
/// only when `optional` (TUN was never set up here), and never while the kill switch holds
/// for a connection that had TUN (`held_tun`), whose traffic would go around the tunnel.
/// `Ok` is the warning to show.
#[cfg_attr(target_os = "android", allow(dead_code))]
fn without_tun(why: String, optional: bool, held_tun: bool) -> Result<String> {
    if optional && !held_tun { Ok(why) } else { Err(Error::Core(why)) }
}

/// A connection the kill switch is to bring back.
struct Dropped {
    /// The proxy port the system proxy still leads to.
    port: Option<u16>,
    /// Seconds to wait before each try.
    waits: &'static [u64],
    /// Which drop this is (see `Engine::drops`).
    seq: u64,
}

const RECONNECT_WAITS: &[u64] = &[2, 5, 10];

/// The host of a provider address, lower case, when Kova may download from it. None for
/// a host that is only this computer or an unusable address (`localhost`, loopback,
/// link-local and unspecified addresses): a subscription must not make Kova probe those.
/// Addresses on a LAN stay allowed (a home server).
fn provider_host(url: &str) -> Option<String> {
    let host = reqwest::Url::parse(url).ok()?.host_str()?.trim_matches(['[', ']']).trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || host == "localhost" || host.ends_with(".localhost") {
        return None;
    }
    if host.parse::<std::net::IpAddr>().is_ok_and(fetch::is_local_address) {
        return None;
    }
    Some(host)
}

/// What a refused provider's file holds: one server that can't connect. An empty list
/// would make Mihomo give a group that only uses the provider a built-in DIRECT, which
/// sends its traffic around the proxy.
const REFUSED_PROVIDER: &str = "proxies:\n  - {name: refused-provider, type: socks5, server: 127.0.0.1, port: 1}\n";

/// Whether Kova may download the provider at `url` (or follow a redirect to it). `sub_url`
/// is the address of the Remote subscription it belongs to; None (a local profile, the
/// user's own config) refuses nothing. A provider on the subscription's own host is
/// allowed even when that host is this computer (a local converter).
fn provider_allowed(url: &str, sub_url: Option<&str>) -> bool {
    let Some(sub) = sub_url else { return true };
    provider_host(url).is_some() || url_host(url).is_some_and(|h| url_host(sub) == Some(h))
}

/// The host of an address as `provider_host` writes it, without refusing any.
fn url_host(url: &str) -> Option<String> {
    Some(reqwest::Url::parse(url).ok()?.host_str()?.trim_matches(['[', ']']).trim_end_matches('.').to_ascii_lowercase())
}

impl Engine {
    /// A core rejects the whole config when a rule names a category its geodata lacks,
    /// with a cryptic message. Check first and say what to do.
    async fn check_geodata(&self, opts: &RuntimeOptions) -> Result<()> {
        let (site, ip) = opts.needed_categories();
        let dir = self.paths.cores_dir();
        let info = tokio::task::spawn_blocking(move || crate::geodata::info(&dir, &site, &ip)).await.expect("geodata check");
        if info.files.is_empty() || info.missing.is_empty() {
            return Ok(());
        }
        Err(Error::Other(missing_lists(&info.missing)))
    }

    /// Whether the installed routing data is `source`'s. Files without a marker (they
    /// came with Xray) are the default source's.
    fn has_geodata_of(&self, source: &kova_core::options::GeoSource) -> bool {
        match crate::geodata::marker(&self.paths.cores_dir()) {
            Some(m) => m.source == source.id(),
            None => *source == kova_core::options::GeoSource::Default,
        }
    }

    /// Before a settings change is stored: refuse one that would leave the rules naming
    /// lists the routing data doesn't have. No core starts with that, so the next
    /// connect or reconnect would fail. Nothing is left out to make it work instead:
    /// that could send traffic direct that was to go through the proxy, or let through
    /// what was to be blocked.
    ///
    /// `Some(error)`: the change chose a new source whose data couldn't be downloaded
    /// (and the change can still be made with the data in place).
    ///
    /// When there was something to check, the routing data's lock comes back with the
    /// answer: held until the change is stored, so no update can meanwhile put data in
    /// place that was checked against the settings from before it.
    async fn check_new_lists(&self, new: &RuntimeOptions) -> Result<(Option<tokio::sync::MutexGuard<'_, ()>>, Option<Error>)> {
        let old = self.settings().core;
        let source_changed = old.geodata != new.geodata;
        let (had_site, had_ip) = old.rule_categories();
        let (site, ip) = new.rule_categories();
        let added: Vec<String> = site.iter().filter(|c| !had_site.contains(c)).map(|c| format!("geosite:{c}")).chain(ip.iter().filter(|c| !had_ip.contains(c)).map(|c| format!("geoip:{c}"))).collect();
        if !source_changed && added.is_empty() {
            return Ok((None, None));
        }
        let held = self.geodata_lock.lock().await;
        let cores_dir = self.paths.cores_dir();
        let mut used = cores_dir.clone();
        let mut failed = None;
        if source_changed {
            // Downloaded to the side: the installed data stays until the change is made.
            match crate::geodata::fetch_copy(&cores_dir, &new.geodata, self.fetch_proxy(true).as_deref()).await {
                Ok(copy) => used = copy,
                Err(e) => failed = Some(e),
            }
        } else if self.has_geodata() && !self.has_geodata_of(&new.geodata) {
            // The chosen source couldn't be downloaded before; what is added may be in it.
            let _ = self.refresh_geodata_locked(false).await;
        }
        let missing = tokio::task::spawn_blocking(move || {
            let site: Vec<&str> = site.iter().map(String::as_str).collect();
            let ip: Vec<&str> = ip.iter().map(String::as_str).collect();
            crate::geodata::lacking(&used, &cores_dir, &site, &ip, &added)
        })
        .await
        .expect("geodata check");
        if missing.is_empty() {
            return Ok((Some(held), failed));
        }
        let why = failed.map(|e| format!(" (the chosen source's data could not be downloaded: {e})")).unwrap_or_default();
        Err(Error::Other(format!("Nothing was changed. {}{why}", missing_lists(&missing))))
    }
}

/// IP addresses (as /32 or /128) of the given servers; hostnames are looked up. Best
/// effort: a name that doesn't resolve now is skipped.
async fn resolve_servers<'a>(servers: impl Iterator<Item = (&'a str, u16)>) -> Vec<String> {
    // All at once: with Anti-DPI this is every server of the profile.
    let lookups = servers.map(|(host, port)| async move {
        match host.parse::<std::net::IpAddr>() {
            Ok(ip) => vec![ip],
            Err(_) => match tokio::time::timeout(Duration::from_secs(3), tokio::net::lookup_host((host, port))).await {
                Ok(Ok(it)) => it.map(|a| a.ip()).collect(),
                _ => Vec::new(),
            },
        }
    });
    let mut out = Vec::new();
    for ip in futures_util::future::join_all(lookups).await.into_iter().flatten() {
        let cidr = if ip.is_ipv4() { format!("{ip}/32") } else { format!("{ip}/128") };
        if !out.contains(&cidr) {
            out.push(cidr);
        }
    }
    out
}

/// The certificate SHA-256 of each node whose link turns certificate checks off, for
/// Xray to pin (it no longer accepts "allowInsecure"). With Anti-DPI on the greeting is
/// cut the way Anti-DPI cuts it. Best effort and all at once: a server that doesn't
/// answer gets no pin, and Xray then checks its certificate normally.
async fn cert_pins<'a>(nodes: impl Iterator<Item = &'a Node>, fragment: bool) -> HashMap<String, String> {
    let probes = nodes.filter(|n| n.tls.as_ref().is_some_and(|t| t.insecure && t.reality.is_none() && t.pin.is_none())).map(|n| async move {
        let name = n.tls.as_ref().map_or_else(|| n.server.clone(), |t| t.server_name(&n.server));
        let addr = tokio::net::lookup_host((n.server.as_str(), n.port)).await.ok()?.next()?;
        let pin = crate::tls_probe::leaf_sha256(addr, &name, fragment, Duration::from_secs(6)).await?;
        Some((n.name.clone(), pin))
    });
    futures_util::future::join_all(probes).await.into_iter().flatten().collect()
}

/// Fail early with a clear message instead of letting a core start without its listener.
fn port_available(addr: &str, port: u16) -> Result<()> {
    std::net::TcpListener::bind((addr, port)).map(drop).map_err(|e| {
        // Name the program only when the port really is taken; any other failure (an
        // excluded port range, say) is not that program's doing.
        let by = (e.kind() == std::io::ErrorKind::AddrInUse).then(|| port_owner(addr, port)).flatten();
        port_taken(port, by)
    })
}

fn port_taken(port: u16, by: Option<String>) -> Error {
    let by = by.unwrap_or_else(|| "another program".into());
    Error::Other(format!("Port {port} is already used by {by}. Close it or choose another port in Settings"))
}

/// Mihomo's proxy port needs UDP as well: when it can't have that, Mihomo closes the TCP
/// listener again and runs on with no proxy at all. Kova's other listeners come up
/// without UDP (a SOCKS UDP association in Xray and Shoes gets a port of its own).
fn proxy_udp_available(allow_lan: bool, port: u16) -> Result<()> {
    proxy_udp(allow_lan, port).map(drop).map_err(|_| port_taken(port, None))
}

/// The UDP socket of Mihomo's proxy port, bound the way Mihomo binds it: on this computer
/// only, or with LAN sharing as one wildcard socket for IPv6 and IPv4.
fn proxy_udp(allow_lan: bool, port: u16) -> std::io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Socket, Type};
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, UdpSocket};
    if !allow_lan {
        return UdpSocket::bind((Ipv4Addr::LOCALHOST, port));
    }
    match Socket::new(Domain::IPV6, Type::DGRAM, None).and_then(|s| s.set_only_v6(false).map(|()| s)) {
        Ok(both) => {
            both.bind(&SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)).into())?;
            Ok(both.into())
        }
        // A system without IPv6: Mihomo listens on IPv4 alone.
        Err(_) => UdpSocket::bind((Ipv4Addr::UNSPECIFIED, port)),
    }
}

/// Whether something accepts connections on `port` of this computer.
async fn accepts(port: u16) -> bool {
    // Bounded: Windows takes seconds to give up on a port nothing listens on.
    matches!(tokio::time::timeout(Duration::from_millis(500), tokio::net::TcpStream::connect(("127.0.0.1", port))).await, Ok(Ok(_)))
}

/// File name of the program listening on `addr:port` (never a full path), if it can be found.
#[cfg(windows)]
fn port_owner(addr: &str, port: u16) -> Option<String> {
    let pid = listener_pid(addr.parse().ok()?, port)?;
    let path = crate::programs::path_of(pid)?;
    Path::new(&path).file_name().map(|n| n.to_string_lossy().into_owned())
}

#[cfg(not(windows))]
fn port_owner(_addr: &str, _port: u16) -> Option<String> {
    None
}

/// Whether four table words hold the address `b` (they are its bytes in memory).
#[cfg(windows)]
fn same_v6(words: &[u32], b: std::net::Ipv6Addr) -> bool {
    let o = b.octets();
    (0..4).all(|i| words[i] == u32::from_ne_bytes([o[4 * i], o[4 * i + 1], o[4 * i + 2], o[4 * i + 3]]))
}

#[cfg(windows)]
fn socket_owner_table(mut query: impl FnMut(*mut std::ffi::c_void, &mut u32) -> u32) -> Option<Vec<u32>> {
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;

    // Aligned DWORDs hold the row count followed by the table rows.
    let mut buf = Vec::<u32>::new();
    let mut size = 0u32;
    // The first call asks for the size. The table can grow before the next call.
    for _ in 0..8 {
        let ptr = if buf.is_empty() { std::ptr::null_mut() } else { buf.as_mut_ptr().cast() };
        match query(ptr, &mut size) {
            0 => return (!buf.is_empty()).then_some(buf),
            ERROR_INSUFFICIENT_BUFFER => buf.resize((size as usize).div_ceil(size_of::<u32>()), 0),
            _ => return None,
        }
    }
    None
}

/// The process whose TCP listener conflicts with binding `bind:port`. None for the System
/// process (0, 4), when nothing conflicts, and when the table can't be read.
#[cfg(windows)]
fn listener_pid(bind: std::net::IpAddr, port: u16) -> Option<u32> {
    use std::net::IpAddr;
    use windows_sys::Win32::NetworkManagement::IpHelper::{GetExtendedTcpTable, TCP_TABLE_OWNER_PID_LISTENER};
    use windows_sys::Win32::Networking::WinSock::{AF_INET, AF_INET6};
    // (family, words per row, word index of the local port, word index of the owning pid)
    for (family, row, port_at, pid_at) in [(AF_INET as u32, 6usize, 2usize, 5usize), (AF_INET6 as u32, 14, 5, 13)] {
        let Some(buf) = socket_owner_table(|ptr, size| {
            // SAFETY: ptr is null for a size query or points to size writable bytes.
            unsafe { GetExtendedTcpTable(ptr, size, 0, family, TCP_TABLE_OWNER_PID_LISTENER, 0) }
        }) else { continue };
        let rows = (buf[0] as usize).min((buf.len() - 1) / row);
        for r in buf[1..].chunks_exact(row).take(rows) {
            // The port is in network byte order in the low 16 bits.
            if u16::from_be(r[port_at] as u16) != port || matches!(r[pid_at], 0 | 4) {
                continue;
            }
            let conflicts = if family == AF_INET as u32 {
                // r[1] is the address as its bytes in memory.
                match bind {
                    IpAddr::V4(b) => b.is_unspecified() || r[1] == 0 || r[1] == u32::from_ne_bytes(b.octets()),
                    IpAddr::V6(_) => false,
                }
            } else {
                let unspecified = r[..4].iter().all(|w| *w == 0);
                match bind {
                    // Best effort: a listener on `::` may also take IPv4 (dual stack), and the
                    // table doesn't say whether it does, so it counts as a conflict.
                    IpAddr::V4(_) => unspecified,
                    IpAddr::V6(b) => b.is_unspecified() || unspecified || same_v6(&r[..4], b),
                }
            };
            if conflicts {
                return Some(r[pid_at]);
            }
        }
    }
    None
}

fn host_of(url: &str) -> String {
    url.split("://").nth(1).and_then(|r| r.split(['/', '?', ':']).next()).unwrap_or(url).to_string()
}

/// Split a core's stdout line into (level, message).
fn parse_log(core: &str, line: &str) -> (String, String) {
    if core == "mihomo" {
        // time="..." level=info msg="[TCP] ..."
        let level = line.split("level=").nth(1).and_then(|r| r.split_whitespace().next()).unwrap_or("info");
        let msg = line.split("msg=").nth(1).map(|m| m.trim().trim_matches('"').replace("\\\"", "\"")).unwrap_or_else(|| line.to_string());
        return (level.to_string(), msg);
    }
    // 2025/01/01 00:00:00.000000 [Warning] message
    if let Some(start) = line.find('[')
        && let Some(end) = line[start..].find(']') {
            let lvl = line[start + 1..start + end].to_ascii_lowercase();
            if ["debug", "info", "warning", "error"].contains(&lvl.as_str()) {
                return (lvl, line[start + end + 1..].trim().to_string());
            }
        }
    let msg = line.splitn(3, ' ').nth(2).filter(|_| line.as_bytes().first().is_some_and(u8::is_ascii_digit)).unwrap_or(line);
    ("info".into(), msg.trim().to_string())
}

impl Engine {
    pub fn new(root: impl Into<PathBuf>) -> Result<Arc<Self>> {
        let root = root.into();
        Self::new_with_local_data(root.clone(), Some(root))
    }

    /// Use a separate device-local directory for traffic history when one is available.
    pub fn new_with_local_data(root: impl Into<PathBuf>, history_root: Option<PathBuf>) -> Result<Arc<Self>> {
        let paths = Paths::new(root)?;
        crate::process::end_leftovers(&paths.runtime_dir(), &core_bins(&paths));
        // After that: a core left running must not pass for another app's proxy.
        match sysproxy::recover_at_startup(&paths.proxy_marker()) {
            Ok(true) => tracing::info!("restored the system proxy left behind by a previous session"),
            Ok(false) => {}
            Err(e) => tracing::warn!("could not restore the system proxy: {e}"),
        }
        remove_stale_scratch(&paths.runtime_dir(), ".update.");
        remove_stale_scratch(&paths.runtime_dir(), ".udp-test.");
        crate::geodata::migrate_custom_markers(&paths.cores_dir());
        let settings = Settings::try_load(&paths)?;
        let profiles = ProfileIndex::try_load(&paths)?;
        let (events, _) = broadcast::channel(2048);
        let smart = crate::smart::Smart::load(paths.learned());
        let history = history::History::open(history_root, &paths.root);
        Ok(Arc::new_cyclic(|me| Self {
            status: RwLock::new(Status { mixed_port: settings.core.mixed_port, ..Default::default() }),
            draining: Default::default(),
            paths,
            settings: RwLock::new(settings),
            profiles: RwLock::new(profiles),
            history,
            run: Mutex::new(None),
            delays: RwLock::new(HashMap::new()),
            tun_error: RwLock::new(None),
            geodata_lock: Mutex::new(()),
            smart,
            asked: Default::default(),
            asking: Default::default(),
            tun_fd: std::sync::Mutex::new(None),
            node_checks: Default::default(),
            selecting: Default::default(),
            node_revision: watch::channel(0).0,
            quiet: Default::default(),
            on_mobile: Default::default(),
            wifi_choice: Default::default(),
            network_restarting: Default::default(),
            geodata_failed: Default::default(),
            geodata_settle_ms: std::sync::atomic::AtomicU64::new(GEODATA_SETTLE.as_millis() as u64),
            pending_updates: Default::default(),
            update_failures: Default::default(),
            delay_run: Default::default(),
            speed_runs: Default::default(),
            udp_test: Arc::new(Mutex::new(())),
            udp_interrupt: watch::channel(udp::Interruption::Stopped).0,
            tcp_interrupt: watch::channel(()).0,
            network_dns: Default::default(),
            holding: Default::default(),
            held_tun: Default::default(),
            strict_run: Default::default(),
            tun_losses: Default::default(),
            drops: Default::default(),
            stops: watch::channel(0).0,
            kept_down: Default::default(),
            service_started: Default::default(),
            ready_wait_ms: std::sync::atomic::AtomicU64::new(ready::WAIT.as_millis() as u64),
            events,
            me: me.clone(),
        }))
    }

    /// Android: hand over the VPN interface to run the core on (see `tun_fd`).
    pub fn set_tun_fd(&self, fd: Option<i32>) {
        let mut current = self.tun_fd.lock().unwrap();
        if fd.is_some() {
            // Serialize activation with the last check before publishing a speed row.
            let _runs = self.speed_runs.lock().unwrap();
            self.tcp_interrupt.send_replace(());
        }
        *current = fd;
    }

    pub fn has_tun_fd(&self) -> bool {
        self.tun_fd.lock().unwrap().is_some()
    }

    /// Android: give the VPN interface back, to be closed.
    pub fn take_tun_fd(&self) -> Option<i32> {
        self.tun_fd.lock().unwrap().take()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.events.subscribe()
    }

    fn emit(&self, e: Event) {
        let _ = self.events.send(e);
    }

    fn set_status(&self, f: impl FnOnce(&mut Status)) {
        let mut s = self.status.write().unwrap();
        f(&mut s);
        if s.tun_active || s.draining.is_some() {
            self.interrupt_node_speeds(None);
        }
        if !s.running {
            s.connection_run_id = None;
            s.system_proxy_active = false;
        }
        self.emit(Event::Status(s.clone()));
    }

    pub fn status(&self) -> Status {
        self.status.read().unwrap().clone()
    }

    pub fn settings(&self) -> Settings {
        self.settings.read().unwrap().clone()
    }

    // ------------------------------------------------------------------ settings

    /// Every change of the settings goes through here: made on the ones in use and saved
    /// under the write lock, so no other change can come between and be lost, in memory or
    /// on disk. A refused change or a failed save leaves both as they were. `change` runs
    /// under the lock: it must not read the engine's settings itself. Returns the settings
    /// as they were.
    fn change_settings(&self, change: impl FnOnce(&mut Settings) -> Result<()>) -> Result<Settings> {
        let mut s = self.settings.write().unwrap();
        let mut new = s.clone();
        change(&mut new)?;
        new.save(&self.paths)?;
        if new.core != s.core || new.auto_switch != s.auto_switch || new.active_profile != s.active_profile
            || new.mobile_server != s.mobile_server || new.combined_skip != s.combined_skip
        {
            self.invalidate_node_checks();
        }
        if new.kill_switch && !s.kill_switch {
            self.udp_interrupt.send_replace(udp::Interruption::KillSwitch);
        }
        if new.active_profile != s.active_profile || new.core.anti_dpi != s.core.anti_dpi || new.core.tun.enabled != s.core.tun.enabled
            || new.core.hidden_countries != s.core.hidden_countries || new.core.hidden_protocols != s.core.hidden_protocols
        {
            self.interrupt_node_speeds(None);
        } else if new.combined_skip != s.combined_skip {
            self.interrupt_node_speeds(Some(COMBINED));
        }
        Ok(std::mem::replace(&mut *s, new))
    }

    pub async fn update_settings(&self, new: Settings) -> Result<()> {
        let before = self.settings();
        let (geodata, download_failed) = self.check_new_lists(&new.core).await?;
        let old = self.store_settings(&before, new, Rule::problem)?;
        // Noted under the lock, so a connection that comes up now knows of it.
        if download_failed.is_some() {
            self.note_geodata(self.settings().core.geodata, false, true);
        }
        drop(geodata);
        self.apply_change_from(old, download_failed).await
    }

    /// Store `new`, a whole settings save prepared from `before`; returns the settings as
    /// they were. Nothing is set off: see `apply_change_from`.
    fn store_settings(&self, before: &Settings, new: Settings, rule_problem: fn(&Rule) -> Option<&'static str>) -> Result<Settings> {
        self.change_checked_with_rules(rule_problem, move |s| {
            // Preparing it can take a download: what changed meanwhile stays. Merged here,
            // under the write lock, so nothing can change in between.
            let mut new = if *s == *before { new } else { rebased(before, new, s.clone()) };
            // These change only through their own engine calls (select, set_active_profile);
            // a settings save from the UI carries a possibly stale copy of them.
            new.core.secret = s.core.secret.clone();
            new.core.local_password = s.core.local_password.clone();
            new.device_id = s.device_id.clone();
            new.active_profile = s.active_profile.clone();
            new.selections = s.selections.clone();
            new.xray_selection = s.xray_selection.clone();
            // Favorites change only through set_favorites (and a backup import, remove_profile):
            // a whole-settings save prepared earlier carries a stale list that must not come back.
            new.favorites = s.favorites.clone();
            *s = new;
        })
    }

    /// `change_settings` for what the user can type, which is checked first.
    fn change_checked(&self, change: impl FnOnce(&mut Settings)) -> Result<Settings> {
        self.change_checked_with_rules(Rule::problem, change)
    }

    fn change_checked_with_rules(&self, rule_problem: fn(&Rule) -> Option<&'static str>, change: impl FnOnce(&mut Settings)) -> Result<Settings> {
        self.change_settings(|s| {
            // What is new only: a rule or address saved earlier must not block every
            // other change.
            let (rules, test_url) = (s.core.custom_rules.clone(), s.core.test_url.clone());
            change(s);
            // One switched off is left out of every config, so it can do no harm; it is
            // checked when it is switched on.
            if let Some((r, why)) = s.core.custom_rules.iter().filter(|r| !r.disabled).find_map(|r| {
                rule_problem(r).filter(|_| !rules.iter().any(|old| r.same_route(old))).map(|why| (r, why))
            }) {
                return Err(Error::Other(format!("The rule \"{}\" can't be used: {why}", r.value.trim())));
            }
            match s.core.test_url_problem().filter(|_| s.core.test_url != test_url) {
                Some(why) => Err(Error::Other(format!("The test address can't be used: {why}"))),
                None => Ok(()),
            }
        })
    }

    /// Make `change` to the settings, then do what the difference needs.
    async fn apply_settings(&self, change: impl FnOnce(&mut Settings) + Send) -> Result<()> {
        let old = self.change_checked(change)?;
        self.apply_change_from(old, None).await
    }

    /// The observed connection, or no observation while its lifecycle lock is busy.
    #[cfg(windows)]
    pub fn try_network_run_id(&self) -> Option<Option<u64>> {
        self.run.try_lock().ok().map(|run| run.as_ref().map(|r| r.id))
    }

    /// Capture the connection while dispatch is ready to act, outside the sampling loop.
    #[cfg(windows)]
    pub async fn network_rule_target(&self) -> (u64, Option<u64>) {
        let run = self.run.lock().await;
        (self.stop_epoch(), run.as_ref().map(|r| r.id))
    }

    /// Start a network rule only if it is still current when it gets the run lock.
    /// Returns the identity of this start so a later network entry can target it.
    #[cfg(windows)]
    pub async fn start_for_network(&self, epoch: u64, claim: impl FnOnce() -> bool) -> Result<Option<u64>> {
        self.start_when(epoch, claim, |opts| self.launch(Purpose::Main, opts)).await
    }

    /// Apply a Windows network's disconnect rule to the observed lifecycle only.
    #[cfg(windows)]
    pub async fn stop_for_network(&self, epoch: u64, run_id: Option<u64>, claim: impl FnOnce() -> bool) -> Result<()> {
        let run = self.run.lock().await;
        if run.as_ref().map(|r| r.id) != run_id || !self.stops.send_if_modified(|current| {
            if *current != epoch || self.is_kept_disconnected() || !claim() {
                return false;
            }
            *current = current.wrapping_add(1);
            true
        }) {
            return Ok(());
        }
        self.udp_interrupt.send_replace(udp::Interruption::Stopped);
        self.stop_locked(run).await
    }

    /// Save a Windows network's routing mode and apply it to the observed run if present.
    #[cfg(windows)]
    pub async fn set_network_routing_mode(&self, epoch: u64, run_id: Option<u64>, mode: Mode, claim: impl FnOnce() -> bool) -> Result<()> {
        let run = self.run.lock().await;
        if run.as_ref().map(|r| r.id) != run_id || self.stop_epoch() != epoch
            || self.is_kept_disconnected() || !claim() || self.settings().core.mode == mode
        {
            return Ok(());
        }
        self.change_checked(|settings| settings.core.mode = mode)?;
        self.apply_current_mode(run, epoch, mode).await.map(|_| ())
    }

    /// Apply a saved mode to the current run. The same lock serializes manual and
    /// automatic patches and keeps the controller, bookkeeping and snapshot on one run.
    /// The result says whether the caller can still apply proxy settings to that run.
    async fn apply_current_mode(&self, mut run: tokio::sync::MutexGuard<'_, Option<Running>>, epoch: u64, mode: Mode) -> Result<bool> {
        if self.stop_epoch() != epoch || self.is_kept_disconnected() {
            return Ok(false);
        }
        let Some(r) = run.as_mut() else { return Ok(false) };
        if self.settings().core.mode != mode {
            return Ok(true);
        }
        let mut cancel = self.stops.subscribe();
        let patch = tokio::select! {
            biased;
            _ = cancel.wait_for(|current| *current != epoch) => return Ok(false),
            result = async {
                let api = r.api.clone()?;
                let _choice = self.changing_selection().await;
                api.set_mode(mode).await.ok()?;
                Self::record_live_mode(r, mode);
                // Probes in flight may have used the old mode, even if the
                // connection snapshot is empty or temporarily unavailable.
                api.note_interruption();
                // Capture connections while the observed run still owns the API port.
                // The client bounds this request, and a stop can cancel it above.
                let snapshot = api.connections().await.ok();
                Some((api, snapshot))
            } => result,
        };
        let Some((api, snapshot)) = patch else {
            // Mode is outside the changes a live config reload can take. Restart
            // this same run if the rejected mode is still the desired setting.
            if self.settings().core.mode == mode {
                self.restart_locked_at(run, epoch).await?;
                return Ok(false);
            }
            return Ok(true);
        };
        drop(run);
        if let Some(snapshot) = snapshot {
            // A replacement core may reuse the API port. Send only specific IDs
            // captured from the observed run, and quit sending when its epoch ends.
            let ids = snapshot.connections.into_iter()
                .filter(|c| mode != Mode::Direct || crate::mihomo_api::Closing::NotDirect.applies_to(&c.chains))
                .map(|c| c.id).collect();
            tokio::select! {
                biased;
                _ = cancel.wait_for(|current| *current != epoch) => {}
                () = api.close_each(ids) => {}
            }
        }
        Ok(true)
    }

    /// Record the mode after the running core accepts it.
    fn record_live_mode(r: &mut Running, mode: Mode) {
        r.known.mode = mode;
        if let Some(live) = r.live.as_mut() {
            live.settings.mode = mode;
            live.opts.mode = mode;
        }
    }

    /// Do what the settings now in use need, compared with `old`. They are stored
    /// already: an error here is about putting them into effect. `download_failed`: the
    /// new routing data source was tried just now (see `check_new_lists`).
    async fn apply_change_from(&self, mut old: Settings, download_failed: Option<Error>) -> Result<()> {
        let mode_epoch = self.stop_epoch();
        let mut new = self.settings();
        old.core = old.core.without_rule_metadata();
        new.core = new.core.without_rule_metadata();
        // A new source stays chosen when its files can't be downloaded (the background
        // updater tries again) and the rest of the change still applies; the error is
        // returned at the end.
        let mut geodata_error = download_failed;
        if geodata_error.is_none() && old.core.geodata != new.core.geodata {
            geodata_error = self.refresh_geodata_files(false).await.err();
        }
        // Turning the kill switch (or the system proxy) off lets go of a hold.
        if (!new.kill_switch || !new.system_proxy) && self.holding.load(std::sync::atomic::Ordering::Relaxed) {
            let _run = self.run.lock().await;
            let held = self.holding.load(std::sync::atomic::Ordering::Relaxed);
            self.lift_hold();
            if held && !self.status().running {
                let _ = self.release_proxy();
                self.set_status(|s| s.error = None);
            }
        }
        // A changed server for mobile data takes over at once while on mobile data.
        if old.mobile_server != new.mobile_server && self.on_mobile.load(std::sync::atomic::Ordering::Relaxed) {
            self.apply_network_choice(false).await;
        }
        if !self.status().running {
            // A launch may already have copied the old settings. Wait for it to
            // publish its run before deciding there is no live change to apply.
            let mut run = self.run.lock().await;
            if run.is_none() {
                if drain::differ_beyond_mode(&old.core, &new.core) || (old.keep_direct && !new.keep_direct) {
                    self.stop_draining(&mut run).await;
                }
                self.set_status(|s| s.mixed_port = new.core.mixed_port);
                return geodata_error.map_or(Ok(()), Err);
            }
        }
        let proxy_changed = old.system_proxy != new.system_proxy || old.proxy_bypass != new.proxy_bypass;
        // Settings that need lists the installed files don't have must not cost the
        // connection: the core stays as it is.
        if geodata_error.is_some() && self.check_geodata(&new.core).await.is_err() {
            if proxy_changed {
                let _run = self.run.lock().await;
                self.apply_system_proxy()?;
            }
            return geodata_error.map_or(Ok(()), Err);
        }
        // Without the new files, a restart for the source alone would change nothing.
        let mut wanted = new.core.clone();
        if geodata_error.is_some() {
            wanted.geodata = old.core.geodata.clone();
        }
        let combined_changed = new.active_profile.as_deref() == Some(COMBINED) && old.combined_skip != new.combined_skip;
        let core_changed = old.core != wanted || combined_changed;
        let mode_only = core_changed && !combined_changed
            && (RuntimeOptions { mode: new.core.mode, ..old.core.clone() }) == wanted;
        let epoch = if mode_only { mode_epoch } else { self.stop_epoch() };
        let mut loaded = false;
        if mode_only {
            let run = self.run.lock().await;
            loaded = self.apply_current_mode(run, epoch, new.core.mode).await?;
        } else if core_changed {
            // Rules and groups alone are loaded into the running core, so open
            // connections stay; anything else starts it over.
            loaded = !combined_changed && self.reload_live(epoch, Update::Settings, None).await;
            if !loaded && self.stop_epoch() == epoch {
                self.restart_at(epoch).await?;
            }
        }
        // A restart sets the system proxy itself; after a disconnect it stays released.
        if proxy_changed && (!core_changed || (loaded && self.stop_epoch() == epoch)) {
            let _run = self.run.lock().await;
            self.apply_system_proxy()?;
        }
        geodata_error.map_or(Ok(()), Err)
    }

    /// Stores the favorites (keys are "<profile id>/<server>") and returns what was kept.
    /// Keys of profiles that no longer exist are dropped. Only this list is saved: no core
    /// restart and no other setting is touched, so a star never waits for or fails with a
    /// settings save.
    pub async fn set_favorites(&self, favorites: Vec<String>) -> Result<Vec<String>> {
        let ids: Vec<String> = self.profiles.read().unwrap().profiles.iter().map(|p| p.id.clone()).collect();
        let favorites = live_favorites(favorites, &ids);
        self.change_settings(|s| {
            s.favorites = favorites.clone();
            Ok(())
        })?;
        Ok(favorites)
    }

    /// Refresh capture status after a desktop proxy change, and report a newly lost proxy.
    pub fn refresh_system_proxy(&self) -> bool {
        if cfg!(target_os = "android") {
            return false;
        }
        // Serialize the observation with setting and releasing the proxy. A connect or
        // disconnect in progress will publish its own status.
        let Ok(run) = self.run.try_lock() else { return false };
        let status = self.status();
        if run.is_none() || !status.running {
            return false;
        }
        self.observe_system_proxy(status.mixed_port)
    }

    fn observe_system_proxy(&self, port: u16) -> bool {
        let owned = self.proxy_owned(port);
        let lost = self.set_system_proxy_active(owned.as_ref().is_ok_and(|&active| active));
        lost && owned.is_ok()
    }

    fn proxy_owned(&self, port: u16) -> Result<bool> {
        if cfg!(target_os = "android") {
            return Ok(false);
        }
        sysproxy::is_ours(&self.paths.proxy_marker(), &format!("127.0.0.1:{port}"))
    }

    /// Whether apps that use the system proxy are held offline by it: it leads to `port`,
    /// as Kova set it or edited since.
    fn proxy_holds(&self, port: u16) -> bool {
        !cfg!(target_os = "android") && sysproxy::leads_here(&self.paths.proxy_marker(), &format!("127.0.0.1:{port}")).unwrap_or(false)
    }

    /// Publish changes only; the desktop polls even while the window is hidden.
    fn set_system_proxy_active(&self, active: bool) -> bool {
        let mut status = self.status.write().unwrap();
        let active = status.running && active;
        let was_active = status.system_proxy_active;
        if active != was_active {
            status.system_proxy_active = active;
            self.emit(Event::Status(status.clone()));
        }
        was_active && !active
    }

    /// Change the system proxy while holding the run lock, as for release_proxy.
    fn apply_system_proxy(&self) -> Result<()> {
        // Android uses its own VPN. During shutdown or an update, stop owns the proxy.
        if cfg!(target_os = "android") || self.is_kept_disconnected() {
            return Ok(());
        }
        let settings = self.settings();
        let status = self.status();
        if !settings.system_proxy || !status.running {
            // A connection that dropped just before: the kill switch's hold stays.
            if settings.system_proxy && self.holding.load(std::sync::atomic::Ordering::Relaxed) && self.proxy_holds(status.mixed_port) {
                return Ok(());
            }
            return self.release_proxy();
        }
        let port = status.mixed_port;
        let result = sysproxy::enable(&self.paths.proxy_marker(), &format!("127.0.0.1:{port}"), &settings.proxy_bypass);
        let owned = result.as_ref().copied().unwrap_or_else(|_| self.proxy_owned(port).unwrap_or(false));
        self.set_system_proxy_active(owned);
        result.map(|_| ())
    }

    /// Give back the proxy recorded in the recovery marker, while holding the run lock.
    fn release_proxy(&self) -> Result<()> {
        if cfg!(target_os = "android") {
            return Ok(());
        }
        let result = sysproxy::disable(&self.paths.proxy_marker());
        let status = self.status();
        let owned = result.is_err() && status.running && self.proxy_owned(status.mixed_port).unwrap_or(false);
        self.set_system_proxy_active(owned);
        result
    }

    // ------------------------------------------------------------------ profiles

    pub fn profiles(&self) -> Vec<Profile> {
        self.profiles.read().unwrap().profiles.clone()
    }

    fn profiles_changed(&self, changed_id: Option<&str>) {
        self.emit(Event::Profiles { changed_id: changed_id.map(str::to_owned) });
    }

    fn save_profiles(&self, changed_id: Option<&str>) -> Result<()> {
        self.profiles.read().unwrap().save(&self.paths)?;
        self.profiles_changed(changed_id);
        Ok(())
    }

    fn fetch_proxy(&self, via_proxy: bool) -> Option<String> {
        if via_proxy { self.proxy_url() } else { None }
    }

    /// Download a subscription the profile's way and, when that can't reach the server
    /// while Kova is connected, the other way: through the proxy where the provider's
    /// site is blocked, directly where the provider refuses the server's address. A
    /// server that answers with an error is not asked again.
    async fn fetch_subscription(&self, url: &str, user_agent: Option<&str>, headers: &[crate::store::Header], via_proxy: bool) -> Result<fetch::Subscription> {
        let device = self.settings().device_id;
        self.fetch_subscription_as(url, user_agent, headers, via_proxy, &device, &fetch::Guard::OPEN).await
    }

    /// Like `fetch_subscription`, with the device id to send (empty: none), and `allow`
    /// held to `guard` (see [`fetch::subscription_guarded`]).
    async fn fetch_subscription_as(&self, url: &str, user_agent: Option<&str>, headers: &[crate::store::Header], via_proxy: bool, device: &str, guard: &fetch::Guard<'_>) -> Result<fetch::Subscription> {
        self.subscription_routes(via_proxy, |proxy| async move {
            fetch::subscription_guarded(url, user_agent, headers, proxy.as_deref(), device, guard).await
        }).await
    }

    async fn subscription_routes<Fut>(&self, via_proxy: bool, attempt: impl Fn(Option<String>) -> Fut) -> Result<fetch::Subscription>
    where
        Fut: std::future::Future<Output = Result<fetch::Subscription>>,
    {
        match attempt(self.fetch_proxy(via_proxy)).await {
            Err(e @ Error::Net(_)) if self.status().running => {
                let other = if via_proxy { None } else { self.proxy_url() };
                match attempt(other).await {
                    Ok(sub) => {
                        let how = if via_proxy { "directly" } else { "through the proxy" };
                        self.emit(Event::Log { source: "kova".into(), level: "info".into(), message: format!("the subscription was downloaded {how}, the usual way failed") });
                        Ok(sub)
                    }
                    Err(_) => Err(e),
                }
            }
            other => other,
        }
    }

    /// The proxy port as a URL for Kova's own requests while connected, with Kova's
    /// login where the port asks for one (Android).
    pub fn proxy_url(&self) -> Option<String> {
        let st = self.status();
        if !st.running {
            return None;
        }
        Some(match self.proxy_login() {
            Some((user, password)) => format!("http://{user}:{password}@127.0.0.1:{}", st.mixed_port),
            None => format!("http://127.0.0.1:{}", st.mixed_port),
        })
    }

    /// Kova's login on the proxy port, where the port asks it of Kova (Android).
    fn proxy_login(&self) -> Option<(String, String)> {
        let password = self.settings().core.local_password;
        (self.has_tun_fd() && !password.is_empty()).then(|| (kova_core::options::LOCAL_USER.to_string(), password))
    }

    /// Add without granting new certificate trust. Interactive imports use
    /// the prepared profile returned by the first step to ask about its authorities.
    pub async fn add_profile(&self, input: &str, name: Option<String>) -> Result<Profile> {
        match self.begin_profile_import(input, name).await? {
            ProfileImport::Added(profile) => Ok(profile),
            ProfileImport::NeedsConsent(import) => self.finish_profile_import(import, false).await,
        }
    }

    pub async fn begin_profile_import(&self, input: &str, name: Option<String>) -> Result<ProfileImport> {
        let input = input.trim();
        let is_url = (input.starts_with("http://") || input.starts_with("https://")) && !input.contains(char::is_whitespace);
        let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
        if is_url {
            let history_generation = self.history.generation();
            let sub = self.fetch_subscription(input, None, &[], true).await?;
            let parsed = subscription::parse(&sub.body)?;
            let body = subscription::without_xray_certificate_authorities(&sub.body, parsed.format).map_or(sub.body, |(_, stripped)| stripped);
            let profile = Profile {
                id,
                name: name.or(sub.title).unwrap_or_else(|| host_of(input)),
                source: Source::Remote { url: input.to_string(), backup_urls: Vec::new(), user_agent: None, update_hours: sub.update_hours.unwrap_or(12), via_proxy: true, headers: Vec::new() },
                format: parsed.format,
                core: CorePreference::Auto,
                node_count: parsed.nodes.len(),
                usage: sub.usage,
                updated_at: now(),
                warnings: parsed.warnings,
                support_url: sub.support_url,
                announce: sub.announce,
            };
            return self.store_imported_profile(&body, profile, false, sub.complete_usage.then_some(history_generation)).await.map(ProfileImport::Added);
        }
        let parsed = subscription::parse(input)?;
        let authorities = subscription::without_certificate_authorities(input, &parsed)?;
        let default_name = if parsed.nodes.len() == 1 { parsed.nodes[0].name.clone() } else { format!("Imported · {} nodes", parsed.nodes.len()) };
        let profile = Profile {
            id,
            name: name.unwrap_or(default_name),
            source: Source::Local,
            format: parsed.format,
            core: CorePreference::Auto,
            node_count: parsed.nodes.len(),
            usage: None,
            updated_at: now(),
            warnings: parsed.warnings,
            support_url: None,
            announce: None,
        };
        if let Some((authorities, stripped)) = authorities {
            return Ok(ProfileImport::NeedsConsent(ProfileConsent { profile, body: input.to_string(), stripped, authorities }));
        }
        self.store_imported_profile(input, profile, false, None).await.map(ProfileImport::Added)
    }

    pub async fn finish_profile_import(&self, import: ProfileConsent, allow_authorities: bool) -> Result<Profile> {
        let ProfileConsent { profile, body, stripped, .. } = import;
        let approve_xray = allow_authorities && xray_authority_format(profile.format);
        let body = if allow_authorities { body } else { stripped };
        self.store_imported_profile(&body, profile, approve_xray, None).await
    }

    async fn store_imported_profile(&self, body: &str, profile: Profile, approve_xray: bool, history_generation: Option<u64>) -> Result<Profile> {
        let id = &profile.id;
        self.paths.write_body(id, body)?;
        if approve_xray {
            self.paths.approve_xray_body(id, body)?;
        }
        {
            let mut profiles = self.profiles.write().unwrap();
            self.interrupt_node_speeds(Some(id));
            profiles.profiles.push(profile.clone());
            if let Some(generation) = history_generation {
                self.history.record_usage(generation, id, profile.updated_at, profile.usage.as_ref());
            }
        }
        let first = self.settings().active_profile.is_none();
        self.save_profiles(Some(id))?;
        if first {
            self.set_active_profile(id).await?;
        }
        Ok(profile)
    }

    pub async fn update_profile(&self, id: &str) -> Result<Profile> {
        let (p, ticket) = {
            let idx = self.profiles.read().unwrap();
            let p = idx.get(id).cloned().ok_or_else(|| Error::Other("profile not found".into()))?;
            if !matches!(p.source, Source::Remote { .. }) {
                return Ok(p);
            }
            let mut pending = self.pending_updates.lock().unwrap();
            let ticket = pending.entry(id.to_string()).insert_entry(Arc::new(()));
            (p, Arc::downgrade(ticket.get()))
        };
        let history_generation = self.history.generation();
        let result = self.download_update(&p, &ticket).await;
        let updated = {
            let mut idx = self.profiles.write().unwrap();
            let e = idx.get_mut(id).ok_or_else(|| Error::Other("the profile was removed during the update".into()))?;
            // Edits, a newer update and even a same-second content save invalidate the
            // old request. It must not replace the body, metadata or retry schedule.
            if ticket.strong_count() == 0 || e.source != p.source {
                return Err(Error::Other("The profile changed during the update".into()));
            }
            self.pending_updates.lock().unwrap().remove(id);
            let record_failure = |_: &Error| {
                let mut failures = self.update_failures.lock().unwrap();
                let f = failures.entry(id.to_string()).or_default();
                *f = (f.0.saturating_add(1), now());
            };
            let (sub, parsed) = result.inspect_err(record_failure)?;
            let previous = e.clone();
            e.format = parsed.format;
            e.node_count = parsed.nodes.len();
            e.updated_at = now();
            e.usage = sub.usage.or(e.usage.take());
            e.warnings = parsed.warnings;
            // A missing or rejected link withdraws the previous provider link.
            e.support_url = sub.support_url;
            e.announce = sub.announce;
            e.sanitize_metadata();
            let updated = e.clone();
            if let Err(error) = idx.save_update(&self.paths, id, &sub.body) {
                *idx.get_mut(id).expect("profile still locked") = previous;
                record_failure(&error);
                return Err(error);
            }
            self.interrupt_node_speeds(Some(id));
            let usage = updated.usage.as_ref().filter(|_| sub.complete_usage);
            self.history.record_usage(history_generation, id, updated.updated_at, usage);
            self.update_failures.lock().unwrap().remove(id);
            updated
        };
        self.profiles_changed(Some(id));
        self.reload_if_changed(id).await?;
        Ok(updated)
    }

    async fn fetch_update_address(&self, address: &str, via_proxy: bool, headers: &[crate::store::Header], device: &str, ticket: &Weak<()>) -> Result<fetch::Subscription> {
        self.subscription_routes(via_proxy, |proxy| async move {
            // A route retry starts a fresh redirect chain at the original address.
            let allow = subscription_guard(ticket);
            let guard = fetch::Guard { allow: &allow, local_dns_except: None };
            fetch::subscription_guarded(address, None, headers, proxy.as_deref(), device, &guard).await
        }).await
    }

    /// The primary stays the source of the profile and of its provider permissions.
    /// Only addresses saved by the user participate in fallback.
    async fn download_update(&self, p: &Profile, ticket: &Weak<()>) -> Result<(fetch::Subscription, subscription::Parsed)> {
        let Source::Remote { url, backup_urls, user_agent, via_proxy, headers, .. } = &p.source else {
            unreachable!("only remote profiles have updates");
        };
        let device = self.settings().device_id;
        // A client-wide user agent would also follow redirects to unrelated hosts.
        let mut own_headers = headers.clone();
        if let Some(ua) = user_agent
            && !headers.iter().any(|h| h.name.trim().eq_ignore_ascii_case("user-agent"))
        {
            own_headers.push(crate::store::Header { name: "User-Agent".into(), value: ua.clone() });
        }
        if backup_urls.is_empty() {
            let sub = self.fetch_update_address(url, *via_proxy, &own_headers, &device, ticket).await?;
            return parse_update(sub, None);
        }
        let addresses = subscription_addresses(url, backup_urls)?;
        let cores_dir = self.paths.cores_dir();
        let origin = addresses[0].origin();
        for address in addresses {
            let same = address.origin() == origin;
            let (headers, device) = if same { (own_headers.as_slice(), device.as_str()) } else { (&[][..], "") };
            let result = self.fetch_update_address(address.as_str(), *via_proxy, headers, device, ticket).await;
            if let Ok(update) = result.and_then(|sub| parse_update(sub, Some((p.core, url, &cores_dir)))) {
                return Ok(update);
            }
        }
        Err(Error::Other("None of the subscription addresses returned a usable subscription".into()))
    }

    /// Update every remote profile; returns `(profile name, error)` for failures.
    pub async fn update_all(&self) -> Vec<(String, String)> {
        let ids: Vec<(String, String)> = self.profiles().into_iter().filter(|p| matches!(p.source, Source::Remote { .. })).map(|p| (p.id, p.name)).collect();
        let mut failed = Vec::new();
        for (id, name) in ids {
            if let Err(e) = self.update_profile(&id).await {
                failed.push((name, e.to_string()));
            }
        }
        failed
    }

    /// Remote profiles whose auto-update interval has elapsed. One whose update failed
    /// waits longer after each failure (see `update_retry_delay`).
    pub fn profiles_due(&self) -> Vec<String> {
        // The background maintenance loop also runs while disconnected.
        self.history.prune();
        self.profiles_due_at(now())
    }

    fn profiles_due_at(&self, t: i64) -> Vec<String> {
        let profiles = self.profiles();
        let failures = self.update_failures.lock().unwrap();
        profiles
            .into_iter()
            .filter(|p| {
                let Source::Remote { update_hours, .. } = p.source else { return false };
                update_hours > 0
                    && t - p.updated_at >= i64::from(update_hours) * 3600
                    && failures.get(&p.id).is_none_or(|&(n, at)| !(0..update_retry_delay(n, update_hours)).contains(&(t - at)))
            })
            .map(|p| p.id)
            .collect()
    }

    pub async fn remove_profile(&self, id: &str) -> Result<()> {
        self.end_draining().await;
        {
            let mut idx = self.profiles.write().unwrap();
            self.pending_updates.lock().unwrap().remove(id);
            self.interrupt_node_speeds(Some(id));
            idx.profiles.retain(|p| p.id != id);
            self.history.forget_provider(id);
        }
        self.paths.remove_body(id);
        // Favorites are keyed "<profile id>/<server>"; the profile's are of no use now. They
        // go before the profile list is saved and sent, so a settings save the UI makes on
        // seeing the new list can't bring them back.
        let prefix = format!("{id}/");
        let next = self.profiles().first().map(|p| p.id.clone());
        let old = self.change_settings(|s| {
            s.favorites.retain(|k| !k.starts_with(&prefix));
            s.selections.retain(|k, _| !k.starts_with(&prefix));
            if s.active_profile.as_deref() == Some(id) {
                s.active_profile = next.clone();
                s.xray_selection = None;
            }
            Ok(())
        })?;
        self.save_profiles(Some(id))?;
        let combined = old.active_profile.as_deref() == Some(COMBINED) && !old.combined_skip.iter().any(|skip| skip == id);
        if old.active_profile.as_deref() == Some(id) || combined {
            if next.is_none() || (combined && self.combined_members().is_empty()) {
                if self.run.lock().await.is_some() {
                    self.stop().await?;
                }
            } else {
                self.restart().await?;
            }
        }
        Ok(())
    }

    pub async fn set_active_profile(&self, id: &str) -> Result<()> {
        if id != COMBINED && self.profiles.read().unwrap().get(id).is_none() {
            return Err(Error::Other("profile not found".into()));
        }
        self.change_settings(|s| {
            s.active_profile = Some(id.to_string());
            s.xray_selection = None;
            Ok(())
        })?;
        self.profiles_changed(None);
        // restart waits for an in-flight launch, and is a no-op when disconnected.
        self.restart().await
    }

    pub async fn edit_profile(&self, id: &str, patch: ProfilePatch) -> Result<Profile> {
        // Before anything changes: a refused edit leaves the profile as it was.
        if let Some(why) = patch.headers.iter().flatten().find_map(|h| h.problem()) {
            return Err(Error::Other(format!("That header can't be sent: {why}")));
        }
        let core_changed;
        let updated = {
            let mut idx = self.profiles.write().unwrap();
            let p = idx.get_mut(id).ok_or_else(|| Error::Other("profile not found".into()))?;
            // Check the final pair together, before even a name or core change takes effect.
            let previous = p.clone();
            if let Source::Remote { url, backup_urls, headers, user_agent, .. } = &mut p.source
                && (patch.url.is_some() || patch.backup_urls.is_some())
            {
                let primary = patch.url.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(url);
                let addresses = subscription_addresses(primary, patch.backup_urls.as_deref().unwrap_or(backup_urls))?;
                if primary != url.as_str() {
                    if !reqwest::Url::parse(url).is_ok_and(|old| old.origin() == addresses[0].origin()) {
                        // Only explicit replacements below belong to the new origin.
                        headers.clear();
                        *user_agent = None;
                    }
                    p.support_url = None;
                    *url = primary.to_string();
                }
            }
            if let Some(n) = patch.name.filter(|n| !n.trim().is_empty()) {
                p.name = n.trim().to_string();
            }
            core_changed = patch.core.is_some_and(|c| c != p.core);
            if let Some(c) = patch.core {
                p.core = c;
            }
            if let Source::Remote { backup_urls, user_agent, update_hours, via_proxy, headers, .. } = &mut p.source {
                if let Some(h) = patch.headers {
                    *headers = h.into_iter().map(|h| crate::store::Header { name: h.name.trim().into(), value: h.value.trim().into() }).collect();
                }
                if let Some(addresses) = patch.backup_urls {
                    *backup_urls = addresses.into_iter().map(|s| s.trim().to_string()).collect();
                }
                if let Some(ua) = patch.user_agent {
                    *user_agent = Some(ua).filter(|x| !x.trim().is_empty());
                }
                if let Some(h) = patch.update_hours {
                    *update_hours = h;
                }
                if let Some(v) = patch.via_proxy {
                    *via_proxy = v;
                }
            }
            p.sanitize_metadata();
            let updated = p.clone();
            if let Err(error) = idx.save(&self.paths) {
                *idx.get_mut(id).expect("profile still locked") = previous;
                return Err(error);
            }
            self.interrupt_node_speeds(Some(id));
            self.pending_updates.lock().unwrap().remove(id);
            if updated.source != previous.source {
                self.history.forget_provider(id);
            }
            // The edit may be the fix: don't keep the background updater waiting.
            self.update_failures.lock().unwrap().remove(id);
            updated
        };
        self.profiles_changed(Some(id));
        if core_changed {
            self.reload_if_active(id).await?;
        }
        Ok(updated)
    }

    pub fn profile_content(&self, id: &str) -> Result<String> {
        Ok(self.paths.read_body(id)?)
    }

    pub fn profile_content_for_share(&self, id: &str) -> Result<String> {
        // Read the format and body under the same lock as profile edits.
        let (format, body) = {
            let profiles = self.profiles.read().unwrap();
            let profile = profiles.get(id).ok_or_else(|| Error::Other("profile not found".into()))?;
            (profile.format, self.profile_content(id)?)
        };
        Ok(if format == Format::Links { subscription::links_for_share(body) } else { body })
    }

    /// Replace a profile's content after checking it parses (and, for Clash configs,
    /// that Mihomo accepts it).
    pub async fn save_profile_content(&self, id: &str, text: &str) -> Result<()> {
        let parsed = subscription::parse(text)?;
        if parsed.format == Format::Clash {
            let own = self.profiles.read().unwrap().get(id).is_some_and(is_own);
            self.validate_clash(text, own).await?;
        }
        {
            let mut idx = self.profiles.write().unwrap();
            let p = idx.get_mut(id).ok_or_else(|| Error::Other("profile not found".into()))?;
            self.interrupt_node_speeds(Some(id));
            if !self.paths.read_body(id).is_ok_and(|body| body == text) {
                self.paths.clear_xray_approval(id)?;
            }
            self.paths.write_body(id, text)?;
            self.pending_updates.lock().unwrap().remove(id);
            p.format = parsed.format;
            p.node_count = parsed.nodes.len();
            p.warnings = parsed.warnings;
            p.updated_at = now();
        }
        self.save_profiles(Some(id))?;
        self.reload_if_active(id).await
    }

    /// Every profile with its content, and the settings, as backup file text; see
    /// [`crate::backup`].
    pub fn export_backup(&self, password: Option<&str>) -> Result<String> {
        let profiles = self
            .profiles()
            .into_iter()
            .map(|p| crate::backup::BackupProfile { body: self.paths.read_body(&p.id).unwrap_or_default(), profile: p })
            .collect();
        // The install's own secrets stay out of a file that gets passed around; an import
        // never takes them (see `import_backup`).
        let mut settings = self.settings();
        settings.core.secret.clear();
        settings.core.local_password.clear();
        settings.device_id.clear();
        let b = crate::backup::Backup { kova: env!("CARGO_PKG_VERSION").into(), created: now(), settings, profiles };
        crate::backup::write(&b, password)
    }

    /// Add a backup's profiles, skipping ones already here (the same subscription
    /// address, or the same content for a local profile), and with `with_settings` take
    /// its settings too, keeping what belongs to this install. Returns how many profiles
    /// were added and how many skipped. Settings that are stored but can't be put into
    /// effect (routing data that can't be downloaded) don't end the restore: they are
    /// reported as a warning.
    pub async fn import_backup(&self, b: crate::backup::Backup, with_settings: bool) -> Result<(usize, usize)> {
        self.restore_backup(b.prepare_restore()?, with_settings, false).await
    }

    pub async fn restore_backup(&self, restore: crate::backup::PreparedRestore, with_settings: bool, allow_authorities: bool) -> Result<(usize, usize)> {
        let (b, stripped_bodies) = restore.into_parts();
        let mut ids: HashMap<String, String> = HashMap::new(); // backup's id -> id here
        let (mut added, mut skipped) = (0, 0);
        let mut approved_active = None;
        for (bp, stripped) in b.profiles.into_iter().zip(stripped_bodies) {
            let approve_xray = allow_authorities && stripped.is_some() && is_own(&bp.profile) && xray_authority_format(bp.profile.format);
            let incoming = if allow_authorities { &bp.body } else { stripped.as_ref().unwrap_or(&bp.body) };
            let here = self.profiles().into_iter().find(|p| match (&p.source, &bp.profile.source) {
                (Source::Remote { url: a, .. }, Source::Remote { url: b, .. }) => a == b,
                (Source::Local, Source::Local) => self.paths.read_body(&p.id).is_ok_and(|body| &body == incoming),
                _ => false,
            });
            if let Some(p) = here {
                if approve_xray && !self.paths.has_xray_approval(&p.id, incoming) {
                    self.interrupt_node_speeds(Some(&p.id));
                    self.paths.approve_xray_body(&p.id, incoming)?;
                    if self.settings().active_profile.as_deref() == Some(p.id.as_str()) {
                        approved_active = Some(p.id.clone());
                    }
                }
                ids.insert(bp.profile.id, p.id);
                skipped += 1;
                continue;
            }
            let id = uuid::Uuid::new_v4().simple().to_string()[..12].to_string();
            self.paths.write_body(&id, incoming)?;
            if approve_xray {
                self.paths.approve_xray_body(&id, incoming)?;
            }
            let mut p = bp.profile;
            p.sanitize_metadata();
            let old = std::mem::replace(&mut p.id, id.clone());
            ids.insert(old, id);
            let mut profiles = self.profiles.write().unwrap();
            self.interrupt_node_speeds(Some(COMBINED));
            profiles.profiles.push(p);
            added += 1;
        }
        self.save_profiles(None)?;
        if with_settings {
            let here = self.settings();
            let mut s = b.settings;
            // Set per install, or tied to this device.
            s.device_id = here.device_id.clone();
            s.core.secret = here.core.secret.clone();
            s.core.local_password = here.core.local_password.clone();
            s.core.tun_fd = here.core.tun_fd;
            s.core.anti_dpi_port = here.core.anti_dpi_port;
            s.launch_at_login = here.launch_at_login;
            s.start_minimized = here.start_minimized;
            s.vpn_apps = here.vpn_apps.clone();
            // An older backup may hold a range such as `/032`. Its rules are all new here
            // and so checked: left as written, one would end the restore with the profiles
            // already added.
            s.core.custom_rules = s.core.custom_rules.iter().map(|r| {
                let mut rule = r.with_plain_length();
                if let Some((profile, fingerprint, name)) = rule.server.as_deref().and_then(kova_core::rule_target::server_parts)
                    && let Some(id) = ids.get(profile)
                {
                    rule.server = Some(format!("{}{id}/{fingerprint}/{name}", kova_core::rule_target::SERVER));
                }
                rule
            }).collect();
            let active = s.active_profile.take().and_then(|id| if id == COMBINED { Some(id) } else { ids.get(&id).cloned() });
            s.combined_skip = s.combined_skip.iter().filter_map(|id| ids.get(id).cloned()).collect();
            // Favorites are "<profile id>/<server>": the id changed if the profile was added anew.
            let mut favorites: Vec<String> = std::mem::take(&mut s.favorites)
                .into_iter()
                .filter_map(|key| {
                    let (profile, name) = key.split_once('/')?;
                    if profile == COMBINED {
                        return Some(key);
                    }
                    Some(format!("{}/{name}", ids.get(profile)?))
                })
                .collect();
            let selections: HashMap<String, String> = std::mem::take(&mut s.selections)
                .into_iter()
                .filter_map(|(key, member)| {
                    let (profile, group) = key.split_once('/')?;
                    if profile == COMBINED {
                        return Some((key, member));
                    }
                    Some((format!("{}/{group}", ids.get(profile)?), member))
                })
                .collect();
            let xray_selection = s.xray_selection.take();
            // A settings save keeps the choices of profile, servers and favorites; they
            // follow here.
            // A backup may contain enabled rules saved before current rule-entry validation.
            let old = self.store_settings(&here, s, Rule::saved_problem)?;
            let mut failed = self.apply_change_from(old, None).await.err();
            self.change_settings(|s| {
                if let Some(id) = &active {
                    s.active_profile = Some(id.clone());
                    s.xray_selection = xray_selection;
                }
                s.selections.extend(selections);
                // Like the selections: the favorites of this install stay, also one starred
                // while the import ran, and the imported ones join.
                for key in std::mem::take(&mut s.favorites) {
                    if !favorites.contains(&key) {
                        favorites.push(key);
                    }
                }
                s.favorites = favorites;
                Ok(())
            })?;
            if active.is_some() {
                // A live core must start with the restored selections already in place.
                self.profiles_changed(None);
                if let Err(e) = self.restart().await {
                    failed.get_or_insert(e);
                }
            }
            if let Some(e) = failed {
                let text = format!("The backup is restored, but not all of it is in effect: {e}");
                self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: text.clone() });
                self.emit(Event::Notice { text });
            }
        }
        if !with_settings && let Some(id) = approved_active {
            self.reload_if_active(&id).await?;
        }
        if self.settings().active_profile.is_none()
            && let Some(id) = self.profiles().first().map(|p| p.id.clone())
        {
            self.set_active_profile(&id).await?;
        }
        Ok((added, skipped))
    }

    /// Download the profile's http proxy providers here and point Mihomo at the files, so
    /// the servers don't depend on Mihomo reaching the provider (its download goes through
    /// the profile's own `proxy:`, which may not exist yet or may be unreachable from
    /// inside the VPN). A provider that can't be downloaded keeps the copy from the last
    /// run, and with none, stays as it was for Mihomo to try. `sub_url` is the address of
    /// the Remote subscription the config came from (None for a local profile, the user's
    /// own config, where nothing is refused). The device id goes only to a provider on the
    /// subscription's own origin. A provider that points to this computer (loopback and
    /// the like) is refused unless the subscription itself is on that host (a converter
    /// running here): its file holds one server that can't connect, so the groups that
    /// use it have no way out around the proxy and Mihomo doesn't fetch the address.
    ///
    /// Mihomo downloads rule providers itself. One whose address names this computer
    /// outright becomes a list that matches nothing; only the written address is checked,
    /// so a redirect or a DNS name that leads here is still fetched by Mihomo.
    ///
    /// Returns the config and the files it now reads, as (name in Mihomo's folder,
    /// content): a Mihomo that runs elsewhere (in the Kova service) needs them too.
    async fn localize_providers(&self, body: &str, home: &std::path::Path, route: ProviderRoute, sub_url: Option<&str>) -> (String, Vec<(String, String)>) {
        let local: Vec<String> = gen_mihomo::http_rule_providers(body).into_iter().filter(|(_, url)| !provider_allowed(url, sub_url)).map(|(name, _)| name).collect();
        let mut closed = None;
        if !local.is_empty() {
            for name in &local {
                self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: format!("the rule provider {name} was skipped: its address points to this computer") });
                tracing::warn!("rule provider {name} skipped: its address points to this computer");
            }
            // Fails only where the config is unreadable, and then `merge_clash` refuses it.
            closed = gen_mihomo::close_rule_providers(body, &local).ok();
        }
        let body = closed.as_deref().unwrap_or(body);
        let providers = gen_mihomo::http_providers(body);
        if providers.is_empty() {
            return (body.to_string(), Vec::new());
        }
        let ua = gen_mihomo::global_ua(body);
        let mut ready = Vec::new();
        let sub_origin = sub_url.and_then(|s| reqwest::Url::parse(s).ok()).map(|u| u.origin());
        let sub_host = sub_url.and_then(url_host);
        let mut refused = Vec::new();
        for (name, url) in providers {
            let file = home.join(gen_mihomo::provider_file(&name));
            if !provider_allowed(&url, sub_url) {
                self.refuse_provider(&name, &file, &mut ready, &mut refused);
                continue;
            }
            let same_origin = sub_origin.as_ref().is_some_and(|origin| reqwest::Url::parse(&url).is_ok_and(|u| u.origin() == *origin));
            let device = if same_origin { self.settings().device_id } else { String::new() };
            // A local profile is the user's own config: no limits. Otherwise every address
            // is checked, and a name that leads to this computer is refused.
            let allow = |u: &str| provider_allowed(u, sub_url);
            let guard = fetch::Guard { allow: &allow, local_dns_except: sub_url.map(|_| sub_host.as_deref().unwrap_or_default()) };
            let agent = Some(ua.as_deref().unwrap_or("clash.meta"));
            let fetched = match route {
                ProviderRoute::Connect { via_proxy } => self.fetch_subscription_as(&url, agent, &[], via_proxy, &device, &guard).await,
                ProviderRoute::Compare => fetch::subscription_guarded(&url, agent, &[], None, &device, &guard).await,
            };
            match fetched {
                // Redirected or resolved to this computer: Mihomo must not fetch it either.
                Err(Error::Refused(_)) => {
                    self.refuse_provider(&name, &file, &mut ready, &mut refused);
                    continue;
                }
                Ok(sub) if gen_mihomo::provider_has_servers(&sub.body) => {
                    if let Some(dir) = file.parent() {
                        let _ = std::fs::create_dir_all(dir);
                    }
                    if std::fs::write(&file, sub.body).is_ok() {
                        ready.push(name);
                        continue;
                    }
                }
                Ok(_) => self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: format!("the provider {name} answered, but with no servers Kova could read") }),
                Err(e) => self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: format!("the provider {name} could not be downloaded: {e}") }),
            }
            // The copy from the last run is better than nothing. A refused provider's
            // stays refused.
            if let Ok(copy) = std::fs::read_to_string(&file)
                && gen_mihomo::provider_has_servers(&copy)
            {
                if copy == REFUSED_PROVIDER {
                    refused.push(name.clone());
                }
                ready.push(name);
            }
        }
        // If this fails the config is not usable as it is either, and `merge_clash` says
        // so; a refused provider never reaches Mihomo with its address.
        match gen_mihomo::localize_providers_closed(body, &ready, &refused) {
            Ok(localized) => {
                let files = ready.iter().map(|name| gen_mihomo::provider_file(name)).filter_map(|f| std::fs::read_to_string(home.join(&f)).ok().map(|text| (f, text))).collect();
                (localized, files)
            }
            Err(_) => (body.to_string(), Vec::new()),
        }
    }

    /// A provider that may not be downloaded gets the fail-closed file and is read from it.
    fn refuse_provider(&self, name: &str, file: &Path, ready: &mut Vec<String>, refused: &mut Vec<String>) {
        self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: format!("the provider {name} was skipped: its address points to this computer") });
        tracing::warn!("provider {name} skipped: its address points to this computer");
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if std::fs::write(file, REFUSED_PROVIDER).is_ok() {
            ready.push(name.to_string());
            refused.push(name.to_string());
        }
    }

    /// Say so when the config made from `body` leaves out certificate authorities it
    /// adds: servers that only those vouch for will not connect.
    fn report_left_out_authorities(&self, body: &str, opts: &RuntimeOptions) {
        if opts.own_profile || !gen_mihomo::adds_certificate_authorities(body) {
            return;
        }
        let message = "the subscription's certificate authorities (tls: custom-certifactes) were left out: only a local profile may add them";
        self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: message.into() });
        tracing::warn!("{message}");
    }

    /// Whether Mihomo takes `text` as the Clash config of a profile that is the user's
    /// own or not (`own_profile`).
    async fn validate_clash(&self, text: &str, own_profile: bool) -> Result<()> {
        let bin = cores::binary_path(&self.paths.cores_dir(), CoreKind::Mihomo);
        if !bin.exists() {
            return Ok(());
        }
        let dir = self.paths.runtime_dir().join("check");
        std::fs::create_dir_all(&dir)?;
        self.seed_geodata(&dir);
        let opts = RuntimeOptions { own_profile, ..self.settings().core };
        let merged = gen_mihomo::merge_clash(text, &opts).map_err(|e| Error::Config(e.to_string()))?;
        let file = dir.join("config.yaml");
        std::fs::write(&file, merged)?;
        let (d, f) = (dir.to_string_lossy().to_string(), file.to_string_lossy().to_string());
        let checked = check_config(&bin, &["-t", "-d", &d, "-f", &f], &dir, &[]).await;
        let _ = std::fs::remove_file(&file);
        checked
    }

    /// Whether the profile `id` is the active one, or part of the active combined list.
    fn in_use(&self, id: &str) -> bool {
        let s = self.settings();
        match s.active_profile.as_deref() {
            Some(COMBINED) => !s.combined_skip.iter().any(|x| x == id),
            active => active == Some(id),
        }
    }

    async fn reload_if_active(&self, id: &str) -> Result<()> {
        if self.in_use(id) {
            self.restart().await?;
        }
        Ok(())
    }

    /// After a subscription update: nothing when it didn't change what the cores were
    /// given. A change is loaded into the running core where that can be done (only the
    /// connections through servers that are gone or changed end), else Kova reconnects,
    /// which ends every open connection, direct ones too.
    async fn reload_if_changed(&self, id: &str) -> Result<()> {
        if !self.in_use(id) {
            return Ok(());
        }
        let epoch = self.stop_epoch();
        // Waits for a connect in progress, which may have read the old content.
        let used = self.run.lock().await.as_ref().map(|r| (r.id, r.nodes.clone(), r.clash.clone()));
        let Some((run, nodes, clash)) = used else { return Ok(()) };
        let fresh = match self.content_changed(&nodes, clash.as_ref()).await? {
            Content::Same => return Ok(()),
            Content::Changed(fresh) => Some(fresh),
            Content::Reconnect => None,
        };
        // A disconnect meanwhile: a connection made after it already has the new content.
        if self.stop_epoch() != epoch {
            return Ok(());
        }
        let loaded = match fresh {
            Some(fresh) => self.reload_live(epoch, Update::Profile { run, fresh }, Some(id)).await,
            None => false,
        };
        if !loaded && self.stop_epoch() == epoch {
            self.restart_at(epoch).await?;
        }
        Ok(())
    }

    /// Whether the active profile would now give the cores something other than `nodes`
    /// and `clash`, which the running connection was made from.
    async fn content_changed(&self, nodes: &[Node], clash: Option<&ClashContent>) -> Result<Content> {
        let (profile, body, now_nodes) = self.active()?;
        if runs_clash_config(&profile) != clash.is_some() {
            return Ok(Content::Reconnect);
        }
        let Some(clash) = clash else {
            return Ok(if now_nodes == nodes { Content::Same } else { Content::Changed(Box::new(Fresh { body, nodes: now_nodes, localized: String::new(), files: Vec::new() })) });
        };
        let sub_url = match &profile.source {
            Source::Remote { url, .. } => Some(url.as_str()),
            _ => None,
        };
        // The proxy providers' lists are Mihomo's servers too, and Kova downloads them.
        // Where they can't be compared the update counts as a change that only a
        // reconnect brings in (it downloads them before TUN is up): a server may have
        // been replaced or withdrawn. Under TUN Kova's own requests go
        // into the tunnel and a name lookup answers with Mihomo's stand-in addresses, so
        // a name that leads to this computer would pass the check: nothing is downloaded
        // then. (On Android Kova is outside the VPN; a TUN that failed to start is none.)
        let providers = gen_mihomo::http_providers(&body).len();
        if providers > 0 {
            let asked_tun = self.run.lock().await.as_ref().is_some_and(|r| r.tun_active);
            let tunnelled = asked_tun && !self.has_tun_fd() && self.tun_error.read().unwrap().is_none();
            if tunnelled || providers > COMPARED_PROVIDERS {
                return Ok(Content::Reconnect);
            }
        }
        // They are downloaded into a folder of their own, so the running
        // Mihomo's files stay as they are; the copies from before stand in for a provider
        // that doesn't answer, as in a connect.
        let home = self.paths.runtime_dir().join("main").join("mihomo");
        let scratch = RemoveOnDrop(crate::store::temp_path(&self.paths.runtime_dir().join("update")));
        let scratch = &scratch.0;
        for (name, _) in gen_mihomo::http_providers(&body) {
            let file = gen_mihomo::provider_file(&name);
            if let Some(dir) = scratch.join(&file).parent() {
                let _ = std::fs::create_dir_all(dir);
                let _ = std::fs::copy(home.join(&file), scratch.join(&file));
            }
        }
        let (config, providers) = self.localize_providers(&body, scratch, ProviderRoute::Compare, sub_url).await;
        if ClashContent::of(&config, &providers) == *clash && now_nodes == nodes {
            return Ok(Content::Same);
        }
        // A reconnect downloads them again; should that fail there, it falls back on
        // these rather than on the old ones.
        for (file, _) in &providers {
            let _ = std::fs::copy(scratch.join(file), home.join(file));
        }
        Ok(Content::Changed(Box::new(Fresh { body, nodes: now_nodes, localized: config, files: providers })))
    }

    // ------------------------------------------------------------------ live reload

    /// Load what the settings and the active profile give now into the running Mihomo,
    /// without restarting it, so open connections stay. `false`: this change can't be
    /// made that way, or trying failed, and the caller reconnects (which gives the core
    /// exactly what the settings say, also after a half-done attempt). `true` also after
    /// a disconnect since `epoch`: there is nothing left to do.
    async fn reload_live(&self, epoch: u64, update: Update, changed_id: Option<&str>) -> bool {
        // Held throughout, so no connect, restart or other reload comes between.
        let mut run = self.run.lock().await;
        let mut cancel = self.stops.subscribe();
        if *cancel.borrow_and_update() != epoch {
            return true;
        }
        let Some(r) = run.as_mut() else { return false };
        let _choice = self.changing_selection().await;
        let Some((mut next, nodes)) = self.next_config(r, update).await else { return false };
        // A Mihomo that has exited leaves its port to whoever takes it. (The service
        // looks at its own.)
        if let Front::Local(p) = &mut r.front
            && p.exited().is_some()
        {
            return false;
        }
        let (Some(api), Some(was)) = (r.api.clone(), r.live.as_deref()) else { return false };
        let main_group = if next.profile.format == Format::Clash { gen_mihomo::main_group_of(&next.body) } else { PROXY.to_string() };
        // A change in the number of pinned listeners needs fresh ports.
        if r.stall.is_some() && (r.main_group == "GLOBAL") != (main_group == "GLOBAL") {
            return false;
        }
        // The same config as the running one is not loaded again: loading closes the
        // connections through a proxy provider's servers.
        if next.config != was.config || next.files != was.files {
            let Ok(before) = api.proxies().await else { return false };
            // Open connections may have to move off the routes the old rules gave them.
            let changes = gen_mihomo::rule_changes(&was.config, &next.config);
            let old_rules = match &changes {
                Some(_) => match api.rules().await {
                    Ok(rules) => rules,
                    Err(_) => return false,
                },
                None => Vec::new(),
            };
            let service = matches!(r.front, Front::Service(_));
            let loaded = tokio::select! {
                done = self.load_config(&api, &next, service) => done,
                // A disconnect waits for the lock held here.
                _ = async { let _ = cancel.wait_for(|e| *e != epoch).await; } => return true,
            };
            if let Err(e) = loaded {
                self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: format!("the change could not be applied to the running core, reconnecting: {e}") });
                return false;
            }
            r.known.loaded();
            // As after a connect, then what was chosen just before, which may differ
            // from the saved choice (a server picked after one stopped answering). A
            // choice that is gone is refused by Mihomo and the above stands.
            let _ = api.select("GLOBAL", &main_group).await;
            self.restore_selections(&api).await;
            for g in before.groups.iter().filter(|g| g.kind == "Selector" && !g.now.is_empty()) {
                let now = if g.name == "GLOBAL" && g.now == r.main_group { &main_group } else { &g.now };
                let _ = api.select(&g.name, now).await;
            }
            // Mihomo keeps the connections made through a server of the config's own that
            // is gone or changed, those through a group that now chooses otherwise, and
            // those the old rules routed.
            let mut kept = gen_mihomo::unchanged_servers(&was.config, &was.files, &next.config, &next.files);
            // A server the core doesn't have now (hidden by a provider's filters, say) is
            // not kept, though a list still names it.
            if let Some(kept) = &mut kept {
                let Ok(now) = api.proxies().await else { return false };
                kept.retain(|name| now.proxies.contains_key(name));
            }
            let groups = gen_mihomo::changed_groups(&was.config, &next.config);
            let after = match &changes {
                Some(_) => match api.rules().await {
                    Ok(rules) => rules,
                    Err(_) => return false,
                },
                None => Vec::new(),
            };
            let rerouted = changes.as_ref().map(|changes| Rerouted { before: &old_rules, after: &after, changes });
            if (kept.is_some() || !groups.is_empty() || rerouted.is_some()) && api.close_stale(kept.as_ref(), &groups, rerouted.as_ref()).await.is_err() {
                return false;
            }
        }
        if let Some(task) = next.learner.take() {
            task.abort();
            r.tasks.retain(|t| t.id() != task.id());
        }
        if let Some(sm) = next.opts.smart.clone() {
            let task = self.spawn_learner(api.clone(), sm);
            next.learner = Some(task.abort_handle());
            r.tasks.push(task);
        }
        r.nodes = nodes;
        r.clash = runs_clash_config(&next.profile).then(|| ClashContent::of(&next.localized, &next.files));
        r.main_group = main_group;
        r.known.change(lookup::Known::of(&next.opts, (next.profile.format == Format::Clash).then_some(next.localized.as_str())));
        let plan = next.plan.clone();
        r.live = Some(Box::new(next));
        self.set_status(|s| {
            s.bridged = plan.bridged;
            s.dropped = plan.dropped;
        });
        self.emit(Event::Log { source: "kova".into(), level: "info".into(), message: "the change was applied without reconnecting".into() });
        // The groups and servers may be others now.
        self.profiles_changed(changed_id);
        true
    }

    /// The config the running connection `r` would have after `update`, and the servers
    /// it is made from. `None` when it takes more than loading a config: something other
    /// than servers, groups and rules differs, a helper core would need another config,
    /// or there is no telling.
    async fn next_config(&self, r: &Running, update: Update) -> Option<(Live, Vec<Node>)> {
        let was = r.live.as_deref()?;
        // A TUN that failed to start would be tried again by a new config.
        if self.tun_error.read().unwrap().is_some() {
            return None;
        }
        let settings = self.settings().core.without_rule_metadata();
        let (profile, body, nodes) = self.active().ok()?;
        let url = |p: &Profile| match &p.source {
            Source::Remote { url, .. } => Some(url.clone()),
            _ => None,
        };
        if profile.id != was.profile.id || profile.format != was.profile.format || profile.core != was.profile.core || url(&profile) != url(&was.profile) {
            return None;
        }
        let mut next = was.clone();
        let from_settings = match update {
            Update::Settings => {
                let same_content = nodes == r.nodes && (profile.format != Format::Clash || gen_mihomo::canonical_yaml(&body) == gen_mihomo::canonical_yaml(&was.body));
                if was.settings.with_routing_of(&settings) != settings || !same_content {
                    return None;
                }
                true
            }
            Update::Profile { run, fresh } => {
                // Changed again since it was compared, or compared with another connection.
                if r.id != run || was.settings != settings || fresh.body != body || fresh.nodes != nodes {
                    return None;
                }
                next.body = fresh.body;
                next.localized = fresh.localized;
                next.files = fresh.files;
                false
            }
        };
        let planned = if profile.format == Format::Clash && profile.core != CorePreference::Xray {
            Plan { front: CoreKind::Mihomo, bridged: Vec::new(), dropped: Vec::new(), shoes: Vec::new() }
        } else {
            compat::plan(&nodes, profile.core)
        };
        // The helper cores run on with the configs they have.
        if planned.front != CoreKind::Mihomo || named(&nodes, &planned.bridged) != named(&r.nodes, &was.planned.bridged) || named(&nodes, &planned.shoes) != named(&r.nodes, &was.planned.shoes) {
            return None;
        }
        // With Anti-DPI under TUN every server's address is kept out of the tunnel.
        let addresses = |list: &[Node]| list.iter().map(|n| (n.server.clone(), n.port)).collect::<std::collections::BTreeSet<_>>();
        if was.opts.anti_dpi && was.opts.tun.enabled && addresses(&nodes) != addresses(&r.nodes) {
            return None;
        }
        next.plan = Plan { dropped: planned.dropped.clone(), ..was.plan.clone() };
        next.plan.dropped.extend(was.plan.dropped.iter().filter(|(n, _)| was.planned.bridged.contains(n) || was.planned.shoes.contains(n)).cloned());
        next.planned = planned;
        next.opts = was.opts.with_routing_of(&settings);
        next.settings = settings;
        // Smart routing needs Kova's rules in the config (see `launch`). Turning it on
        // or off takes more than a config.
        let smart = next.opts.smart_routing && (profile.format != Format::Clash || next.opts.apply_rules_to_clash_profiles);
        if smart != was.opts.smart.is_some() {
            return None;
        }
        let profile_rules = next.opts.smart_profile_rules && profile.format == Format::Clash;
        let scope = gen_mihomo::smart_scope(&next.opts, profile_rules);
        if let Some(sm) = &mut next.opts.smart {
            sm.scope = scope;
        }
        self.check_geodata(&next.opts).await.ok()?;
        next.config = mihomo_config(profile.format, &next.localized, &nodes, &next.plan, &was.bridges, &next.opts, was.sanitize).ok()?;
        if profile.format == Format::Clash {
            self.report_left_out_authorities(&next.body, &next.opts);
        }
        next.profile = profile;
        // The routing presets also say which resolver answers for their names.
        gen_mihomo::only_routing_differs(&was.config, &next.config, from_settings).then_some((next, nodes))
    }

    /// Give the running Mihomo the config in `next`, itself or through the service.
    async fn load_config(&self, api: &Mihomo, next: &Live, service: bool) -> Result<()> {
        api.note_interruption();
        if service {
            // The service's gate lets no config through to its Mihomo: it takes it
            // itself, and treats it as it does a Start's.
            let reload = crate::service::Request::Reload { config: next.config.clone(), owner_pid: std::process::id(), files: next.files.clone() };
            crate::service::call(&reload, Duration::from_secs(45)).await?;
            return Ok(());
        }
        for (name, text) in &next.files {
            let file = next.home.join(name);
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(file, text)?;
        }
        std::fs::write(next.home.join("config.yaml"), &next.config)?;
        api.reload(&next.config).await
    }

    pub fn profile_nodes(&self, id: &str) -> Result<Vec<NodeView>> {
        self.probe_node_views(id)
    }

    fn stored_profile_nodes(&self, id: &str) -> Result<Vec<Node>> {
        if id == COMBINED {
            return self.combined_nodes();
        }
        let profile = self.profiles.read().unwrap().get(id).cloned().ok_or_else(|| Error::Other("profile not found".into()))?;
        let body = self.profile_content(id)?;
        nodes_for_profile(&body, self.approved_xray_body(&profile, &body))
    }

    fn approved_xray_body(&self, profile: &Profile, body: &str) -> bool {
        is_own(profile) && xray_authority_format(profile.format) && self.paths.has_xray_approval(&profile.id, body)
    }

    /// Specific rule targets of the active profile using its normal generator.
    pub fn rule_servers(&self) -> Result<kova_core::rule_target::ServerTargets> {
        let Ok((profile, body, nodes)) = self.active() else { return Ok(Default::default()) };
        let mut opts = self.settings().core;
        opts.rule_profile = profile.id.clone();
        opts.own_profile = is_own(&profile);
        let mut targets = if runs_clash_config(&profile) {
            gen_mihomo::clash_server_targets(&body, &opts).map_err(|e| Error::Config(e.to_string()))?
        } else if effective_core(profile.core) == CorePreference::Xray {
            gen_xray::node_server_targets(&nodes, &profile.id)
        } else {
            let plan = compat::plan(&nodes, effective_core(profile.core));
            gen_mihomo::node_server_targets(&nodes, &plan, &profile.id)
        };
        let status = self.status();
        if status.running {
            targets.retain(|_, name| !status.dropped.iter().any(|(n, _)| n == name));
        }
        Ok(targets)
    }

    /// Everything known about one server of profile `id` (or of the combined list), for the
    /// details view.
    pub fn node_details(&self, id: &str, name: &str) -> Result<crate::node_details::NodeDetails> {
        let nodes = self.stored_profile_nodes(id)?;
        let node = nodes.iter().find(|n| n.name == name).ok_or_else(|| Error::Other(format!("The server \"{name}\" is not in this profile any more")))?;
        Ok(crate::node_details::details(node))
    }

    /// The profiles in the combined list, in the order of the profile list.
    fn combined_members(&self) -> Vec<Profile> {
        let skip = self.settings().combined_skip;
        self.profiles().into_iter().filter(|p| !skip.contains(&p.id)).collect()
    }

    /// Every combined profile's servers in one list. Clash profiles give their servers
    /// only: their groups and rules belong to that profile alone. A name already taken by
    /// another profile's server gets its own profile's name added.
    fn combined_nodes(&self) -> Result<Vec<Node>> {
        let mut out: Vec<Node> = Vec::new();
        let mut taken = std::collections::HashSet::new();
        for p in self.combined_members() {
            let Ok(body) = self.profile_content(&p.id) else { continue };
            let Ok(mut nodes) = nodes_for_profile(&body, false) else { continue };
            // The body can change format on refresh. Check the actual nodes.
            nodes.retain(kova_core::clash::is_server);
            kova_core::model::dedupe_names(&mut nodes);
            for mut n in nodes {
                if taken.contains(&n.name) {
                    let base = format!("{} · {}", n.name, p.name);
                    let mut name = base.clone();
                    let mut i = 2;
                    while taken.contains(&name) {
                        name = format!("{base} {i}");
                        i += 1;
                    }
                    n.name = name;
                }
                taken.insert(n.name.clone());
                out.push(n);
            }
        }
        if out.is_empty() {
            return Err(Error::Other("The combined profiles have no servers. Add profiles to the list or choose one profile".into()));
        }
        Ok(out)
    }

    /// The combined list as a profile: share-link style, so Kova makes its groups.
    fn combined_profile(&self, nodes: usize) -> Profile {
        Profile {
            id: COMBINED.into(),
            name: "All profiles".into(),
            source: crate::store::Source::Local,
            format: Format::Links,
            core: CorePreference::Auto,
            node_count: nodes,
            usage: None,
            updated_at: 0,
            warnings: Vec::new(),
            support_url: None,
            announce: None,
        }
    }

    fn active(&self) -> Result<(Profile, String, Vec<Node>)> {
        let id = self.settings().active_profile.ok_or_else(|| Error::Other("Add a profile first".into()))?;
        let (p, body, mut nodes) = if id == COMBINED {
            let nodes = self.combined_nodes()?;
            (self.combined_profile(nodes.len()), String::new(), nodes)
        } else {
            let p = self.profiles.read().unwrap().get(&id).cloned().ok_or_else(|| Error::Other("The active profile was removed. Choose another one".into()))?;
            let body = self.profile_content(&id)?;
            let nodes = nodes_for_profile(&body, self.approved_xray_body(&p, &body))?;
            (p, body, nodes)
        };
        // Servers the user hid (by country or protocol) are left out, unless that would
        // leave none.
        let opts = self.settings().core;
        if nodes.iter().any(|n| !opts.hides_node(n)) {
            nodes.retain(|n| !opts.hides_node(n));
        }
        Ok((p, body, nodes))
    }

    // ------------------------------------------------------------------ running

    /// Connect because the user asked to.
    pub async fn start(&self) -> Result<()> {
        self.start_for_user(self.stop_epoch()).await
    }

    /// `start_at` for a connect the user asked for, unlike a restart or a reconnect.
    pub async fn start_for_user(&self, epoch: u64) -> Result<()> {
        self.start_at(epoch).await?;
        // A subscription that couldn't be reached may be reachable through this.
        if self.status().running {
            self.update_failures.lock().unwrap().clear();
        }
        Ok(())
    }

    /// The number of disconnects so far; read it before an action that a disconnect
    /// must cancel, and hand it to `start_at` / `restart_at`.
    pub fn stop_epoch(&self) -> u64 {
        *self.stops.borrow()
    }

    /// The id of the connection that is up, if any.
    async fn run_id(&self) -> Option<u64> {
        self.run.lock().await.as_ref().map(|r| r.id)
    }

    /// Connect, unless `stop` ran since `epoch` was read: then the user disconnected and
    /// nothing is started, which is not an error.
    pub async fn start_at(&self, epoch: u64) -> Result<()> {
        self.start_with(epoch, |opts| self.launch(Purpose::Main, opts)).await
    }

    /// The body of `start_at`, with the launch passed in. `stop` raises the epoch before
    /// it waits for the `run` lock this holds, and the launch is raced against that: when
    /// it changes, the launch future is dropped (the cores it started are killed on drop,
    /// the Kova service is asked to stop what it may have started), the lock is let go and
    /// the status goes back to disconnected without an error. An uncancelled start runs as
    /// it always did.
    async fn start_with<F, Fut>(&self, epoch: u64, launch: F) -> Result<()>
    where
        F: FnOnce(RuntimeOptions) -> Fut,
        Fut: std::future::Future<Output = Result<(Running, Plan)>>,
    {
        self.start_when(epoch, || true, launch).await.map(|_| ())
    }

    async fn start_when<F, Fut>(&self, epoch: u64, claim: impl FnOnce() -> bool, launch: F) -> Result<Option<u64>>
    where
        F: FnOnce(RuntimeOptions) -> Fut,
        Fut: std::future::Future<Output = Result<(Running, Plan)>>,
    {
        if self.is_kept_disconnected() {
            return Ok(None);
        }
        let mut run = self.run.lock().await;
        let mut cancel = self.stops.subscribe();
        if run.is_some() || *cancel.borrow_and_update() != epoch || self.is_kept_disconnected() || !claim() {
            return Ok(None);
        }
        self.set_status(|s| {
            s.busy = true;
            s.error = None;
        });
        // A core left for direct connections holds the ports and TUN: it goes first.
        self.stop_draining(&mut run).await;
        self.service_started.store(false, std::sync::atomic::Ordering::Relaxed);
        let settings = self.settings();
        let opts = settings.core;
        // Hold the test lock until the outcome (including TUN state) is published.
        // An existing test is told to finish before the new core starts.
        let udp_pause = if !cfg!(target_os = "android") && opts.tun.enabled {
            Some(self.pause_udp(udp::Interruption::DesktopTun).await)
        } else if settings.kill_switch {
            Some(self.pause_udp(udp::Interruption::KillSwitch).await)
        } else {
            None
        };
        let launched = tokio::select! {
            biased;
            _ = async { let _ = cancel.wait_for(|e| *e != epoch).await; } => None,
            r = launch(opts.clone()) => Some(r),
        };
        let Some(mut launched) = launched else {
            if self.service_started.swap(false, std::sync::atomic::Ordering::Relaxed) {
                // The lock is held here and a disconnect waits for it: a service that
                // doesn't answer must not keep it for long.
                let undo = async {
                    crate::service::stop_remote().await;
                    // A service that doesn't know about cancelled starts may finish the
                    // Start anyway: look again for a moment, and stop what turns up.
                    for _ in 0..3 {
                        tokio::time::sleep(Duration::from_millis(700)).await;
                        if crate::service::call(&crate::service::Request::Status, Duration::from_secs(2)).await.is_ok_and(|r| r.running) {
                            crate::service::stop_remote().await;
                        }
                    }
                };
                if tokio::time::timeout(Duration::from_secs(5), undo).await.is_err() {
                    tracing::warn!("the Kova service did not answer in time while a connect was cancelled");
                }
            }
            // Cores dropped with the launch are still quitting (Unix).
            crate::process::finish_dropped().await;
            self.set_status(|s| {
                s.busy = false;
                s.running = false;
                s.core = None;
                s.since = None;
                s.tun_active = false;
                s.error = None;
            });
            return Ok(None);
        };
        // Mihomo goes on without a TUN that failed to start: while the kill switch holds
        // for a connection that had TUN, that is no connection.
        let tun_failed = self.tun_error.read().unwrap().clone();
        if let Some(why) = tun_failed
            && self.held_tun.load(std::sync::atomic::Ordering::SeqCst)
            && launched.as_ref().is_ok_and(|(r, _)| r.tun_active)
            && let Ok((r, _)) = std::mem::replace(&mut launched, Err(Error::Core(why)))
        {
            r.shutdown().await;
        }
        match launched {
            Ok((r, plan)) => {
                let strict = self.held_tun.load(std::sync::atomic::Ordering::SeqCst) && r.tun_active;
                self.lift_hold();
                if !strict {
                    self.tun_losses.store(0, std::sync::atomic::Ordering::SeqCst);
                }
                let (ended, unheard) = (r.ended, r.unheard);
                let kind = r.front_kind;
                let run_id = r.id;
                let sidecar = r.sidecar.is_some();
                // Nothing to ask a core that is gone, and asking can take a while.
                let api = r.api.clone().filter(|_| !ended);
                let main_group = r.main_group.clone();
                // TUN can fail after launch decided to use it (another VPN holds the
                // adapter address, a driver problem); Mihomo then keeps running without it.
                let tun_error = self.tun_error.read().unwrap().clone();
                let tun_active = r.tun_active && tun_error.is_none();
                let warning = tun_error.or_else(|| r.warning.clone());
                *run = Some(r);
                // Under the lock, so a disconnect can't finish before this and be undone.
                self.set_status(|s| {
                    s.running = true;
                    s.busy = false;
                    s.core = Some(kind);
                    s.sidecar = sidecar;
                    s.since = Some(now());
                    s.connection_run_id = api.as_ref().map(|_| run_id);
                    s.mixed_port = opts.mixed_port;
                    s.bridged = plan.bridged.clone();
                    s.dropped = plan.dropped.clone();
                    s.tun_active = tun_active;
                    s.warning = warning;
                });
                self.strict_run.store(if strict { run_id } else { 0 }, std::sync::atomic::Ordering::SeqCst);
                // TUN may have failed since it was looked at above.
                self.check_strict_tun();
                // The kill switch holds the system proxy only if that is set when the
                // watchdog takes a core that has ended down, or may have, so it is set
                // before the watchdog can have the lock.
                if (ended || unheard)
                    && self.stop_epoch() == epoch
                    && let Err(e) = self.apply_system_proxy()
                {
                    self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: format!("could not set the system proxy: {e}") });
                }
                drop(udp_pause);
                drop(run);
                // A disconnect from here on has taken the connection down (or will): leave
                // it alone, and don't set the system proxy for it.
                if let Some(api) = api.filter(|_| self.stop_epoch() == epoch) {
                    let _choice = self.changing_selection().await;
                    // Mihomo's GLOBAL group starts on DIRECT, so Global mode would bypass the
                    // proxy. Point it at the main group; a choice the user made in GLOBAL is
                    // restored right after and wins.
                    let _ = api.select("GLOBAL", &main_group).await;
                    self.restore_selections(&api).await;
                    // Connected on mobile data: its own server, over the saved choice.
                    if self.on_mobile.load(std::sync::atomic::Ordering::Relaxed)
                        && let Some(server) = self.settings().mobile_server {
                            self.remember_wifi_choice(run_id, &api, &main_group).await;
                            let _ = api.select(&main_group, &server).await;
                        }
                }
                {
                    // The lock again: a disconnect that comes after this check waits for the
                    // proxy to be set, then releases it.
                    let mut run = self.run.lock().await;
                    let Some(r) = run.as_mut().filter(|r| r.id == run_id && self.stop_epoch() == epoch) else { return Ok(Some(run_id)) };
                    if let Err(e) = self.apply_system_proxy() {
                        self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: format!("could not set the system proxy: {e}") });
                    }
                    if self.has_geodata() {
                        r.tasks.push(self.retry_geodata(epoch, run_id));
                    } else {
                        self.fetch_geodata_through_proxy(epoch, run_id);
                    }
                }
                Ok(Some(run_id))
            }
            Err(e) => {
                // A failed restart must not leave the OS proxy pointing at a dead port,
                // unless the kill switch holds it there on purpose.
                if !self.holding.load(std::sync::atomic::Ordering::Relaxed) {
                    let _ = self.release_proxy();
                }
                self.set_status(|s| {
                    s.busy = false;
                    s.running = false;
                    s.core = None;
                    s.since = None;
                    s.tun_active = false;
                    s.error = Some(e.to_string());
                });
                Err(e)
            }
        }
    }

    /// Make a connect in progress give up, without disconnecting. For a caller that must
    /// wait its turn before it can call `stop` (Android serializes connect and disconnect).
    pub fn cancel_start(&self) {
        self.raise_stop_epoch();
    }

    /// [`Engine::cancel_start`], returning the count it made.
    fn raise_stop_epoch(&self) -> u64 {
        let mut made = 0;
        self.stops.send_modify(|e| {
            *e = e.wrapping_add(1);
            made = *e;
        });
        made
    }

    /// Keep connections and UDP tests from starting for as long as the guard lives, and
    /// tell any active UDP test to stop. Take it, then [`Engine::stop`]. For an update's
    /// installer, which on Windows ends the process without any shutdown, after a prompt
    /// that can take minutes: a connect made then would leave the system proxy on a dead
    /// port.
    pub fn keep_disconnected(&self) -> KeptDisconnected<'_> {
        self.kept_down.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.udp_interrupt.send_replace(udp::Interruption::Stopped);
        KeptDisconnected(&self.kept_down)
    }

    /// Whether a quit or update is keeping this engine disconnected.
    pub fn is_kept_disconnected(&self) -> bool {
        self.kept_down.load(std::sync::atomic::Ordering::SeqCst) > 0
    }

    /// For a quit that can't wait for [`Engine::stop`] any longer: give the system proxy
    /// back and remove the run configs without waiting for the engine's locks. The caller
    /// keeps connections down and ends the process next. On Windows the cores end with it,
    /// including a core kept for direct connections, and the service stops its Mihomo.
    /// Elsewhere nothing would end them before the next start, so they are ended here.
    pub fn release_for_exit(&self) -> Result<()> {
        self.lift_hold();
        // Taken before the cores are asked to quit, so the watchdog can't take it for a
        // dropped connection while the proxy is being given back.
        let run = self.run.try_lock();
        // Before the connect is cancelled: the cores it drops take their pid files along.
        #[cfg(unix)]
        let cores = crate::process::end_cores(&self.paths.runtime_dir(), &core_bins(&self.paths));
        self.cancel_start();
        let proxy = if cfg!(target_os = "android") {
            Ok(())
        } else if run.is_ok() {
            // Avoid the status locks that release_proxy takes.
            sysproxy::disable(&self.paths.proxy_marker())
        } else {
            // An apply or restore under the run lock may still write to the OS. Its
            // recovery marker must survive even if the current OS settings look restored.
            Err(Error::Other("the connection is still being changed; proxy recovery is deferred to the next start".into()))
        };
        // The cores still there after their time to quit are killed.
        #[cfg(unix)]
        if let Some(ending) = cores {
            let _ = ending.join();
        }
        self.remove_run_configs();
        // The provider lists of an update being compared hold the servers' keys too.
        remove_stale_scratch(&self.paths.runtime_dir(), ".update.");
        proxy
    }

    /// Disconnect fully. For the user's own disconnect see [`Engine::disconnect`].
    pub async fn stop(&self) -> Result<()> {
        // Disconnecting lifts the kill switch.
        self.lift_hold();
        // Before waiting for the lock: a connect that holds it gives up on seeing this.
        self.cancel_start();
        self.udp_interrupt.send_replace(udp::Interruption::Stopped);
        // The lock stays held through the shutdown, so a connect can't overlap it.
        let run = self.run.lock().await;
        self.stop_locked(run).await
    }

    async fn stop_locked(&self, mut run: tokio::sync::MutexGuard<'_, Option<Running>>) -> Result<()> {
        // Again under the lock: a dropped connection cleaned up meanwhile sets the hold.
        self.lift_hold();
        self.invalidate_node_checks();
        let taken = run.take();
        self.set_status(|s| s.busy = true);
        let _udp = self.pause_udp(udp::Interruption::Stopped).await;
        let proxy = self.release_proxy();
        if let Some(r) = taken {
            r.shutdown().await;
        }
        self.stop_draining(&mut run).await;
        self.remove_run_configs();
        self.set_status(|s| {
            s.running = false;
            s.busy = false;
            s.core = None;
            s.sidecar = false;
            s.since = None;
            s.tun_active = false;
            s.warning = None;
        });
        drop(run);
        self.emit(Event::Traffic { up: 0, down: 0, up_total: 0, down_total: 0 });
        proxy
    }

    /// The configs written for the cores hold the servers' keys in plain text, which the
    /// cores need while they run; take them away once they stop. Kept: the cores' own
    /// caches next to them, including the server lists Mihomo downloads for a profile's
    /// proxy providers. Mihomo starts from those when the provider can't be reached, so
    /// removing them could leave such a profile with no servers; like the rest of the
    /// data folder they are readable by this user only.
    fn remove_run_configs(&self) {
        for sub in ["main", "tester", "check"] {
            let dir = self.paths.runtime_dir().join(sub);
            for f in [dir.join("xray.json"), dir.join("xray-sidecar.json"), dir.join("shoes.yaml"), dir.join("config.yaml"), dir.join("mihomo").join("config.yaml")] {
                let _ = std::fs::remove_file(f);
            }
        }
    }

    /// Remember the run that requested TUN, even if TUN failed to come up.
    /// Elevation and service readiness can take a while. Leave the watchdog
    /// and user disconnects free to take the run down during setup.
    #[cfg(any(windows, test))]
    pub async fn repair_service<T>(&self, setup: impl std::future::Future<Output = Result<T>>) -> Result<T> {
        let epoch = self.stop_epoch();
        let original = {
            let mut run = self.run.lock().await;
            self.stop_draining(&mut run).await;
            let id = run.as_ref().map(|r| r.id).filter(|_| self.settings().core.tun.enabled);
            if id.is_some() {
                self.invalidate_node_checks();
            }
            id
        };
        let result = setup.await?;
        if let Some(id) = original {
            let run = self.run.lock().await;
            if self.stop_epoch() != epoch || !self.settings().core.tun.enabled {
                return Ok(result);
            }
            // The watchdog may have removed the original run during setup.
            // Leave any replacement alone.
            match run.as_ref() {
                Some(r) if r.id == id => self.restart_locked_at(run, epoch).await?,
                None => {
                    drop(run);
                    self.start_at(epoch).await?;
                }
                _ => {}
            }
        }
        Ok(result)
    }

    /// Re-apply config. The system proxy stays pointed at us across the short gap.
    pub async fn restart(&self) -> Result<()> {
        self.restart_at(self.stop_epoch()).await
    }

    /// `restart`, unless `stop` ran since `epoch` was read: a disconnect during the gap
    /// between the shutdown and the new start is not undone.
    async fn restart_at(&self, epoch: u64) -> Result<()> {
        let run = self.run.lock().await;
        self.restart_locked_at(run, epoch).await
    }

    /// Restart the run already locked by the caller, including a network rule that
    /// has just checked the run's identity and attempted a live mode change.
    async fn restart_locked_at(&self, mut run: tokio::sync::MutexGuard<'_, Option<Running>>, epoch: u64) -> Result<()> {
        if self.stop_epoch() != epoch || self.is_kept_disconnected() {
            return Ok(());
        }
        // Nothing was running (a disconnect got there first): nothing to start over.
        let Some(r) = run.take() else { return Ok(()) };
        self.invalidate_node_checks();
        r.shutdown().await;
        self.set_status(|s| s.running = false);
        drop(run);
        self.start_at(epoch).await
    }

    /// Give a Mihomo home the installed geodata, so a start doesn't depend on Mihomo
    /// downloading it from GitHub (slow or blocked in some countries).
    /// Whether both routing data files are installed.
    fn has_geodata(&self) -> bool {
        let dir = self.paths.cores_dir();
        ["geoip.dat", "geosite.dat"].iter().all(|f| dir.join(f).exists())
    }

    /// Connected without the routing data: download it through the connection, which
    /// works where GitHub itself is blocked, then reconnect with every rule. Tries a few
    /// times with growing pauses while this same connection (`run_id`, started at stop
    /// count `epoch`) stays up; a disconnect or a new connection ends it.
    fn fetch_geodata_through_proxy(&self, epoch: u64, run_id: u64) {
        let me = self.me.clone();
        tokio::spawn(async move {
            for attempt in 1..=5u64 {
                let Some(e) = me.upgrade() else { return };
                if e.stop_epoch() != epoch || e.run_id().await != Some(run_id) {
                    return;
                }
                match e.refresh_geodata_files(false).await {
                    Ok(_) => {
                        // The download can take minutes: look again before reconnecting.
                        if e.stop_epoch() == epoch && e.run_id().await == Some(run_id) {
                            // Data that lacks a list the settings name would only cost
                            // the connection.
                            if let Err(err) = e.check_geodata(&e.settings().core).await {
                                e.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: err.to_string() });
                                e.emit(Event::Notice { text: err.to_string() });
                                return;
                            }
                            let _ = e.restart_at(epoch).await;
                            e.emit(Event::Notice { text: "Routing data downloaded through the server; every rule works now".into() });
                        }
                        return;
                    }
                    Err(err) => tracing::warn!("routing data through the proxy, attempt {attempt}: {err}"),
                }
                drop(e);
                tokio::time::sleep(Duration::from_secs(20 * attempt)).await;
            }
        });
    }

    fn seed_geodata(&self, home: &Path) {
        crate::geodata::share_cached_copies(&self.paths.cores_dir());
        crate::geodata::drop_stale_caches(&self.paths.cores_dir());
        crate::geodata::seed_mihomo_home(&self.paths.cores_dir(), home);
    }

    pub fn geodata_info(&self) -> crate::geodata::GeoInfo {
        let core = self.settings().core;
        let (site, ip) = core.needed_categories();
        let mut info = crate::geodata::info(&self.paths.cores_dir(), &site, &ip);
        info.update_failed = self.geodata_failure(&core.geodata).is_some();
        info
    }

    /// Make the chosen source's routing data active and hand it to every Mihomo home.
    /// Without `force`, a current cached copy is reused instead of downloading again.
    /// Running cores keep their loaded copy until they restart.
    pub async fn refresh_geodata_files(&self, force: bool) -> Result<crate::geodata::Marker> {
        let _one_at_a_time = self.geodata_lock.lock().await;
        self.refresh_geodata_locked(force).await
    }

    /// Remember how an update of `source`'s data went (see `geodata_due`). After a
    /// failure with `retry`, connections try again (see `retry_geodata`).
    fn note_geodata(&self, source: kova_core::options::GeoSource, done: bool, retry: bool) {
        let tries = if retry { GEODATA_TRIES } else { 0 };
        *self.geodata_failed.lock().unwrap() = (!done).then(|| GeodataFailure { source, at: now(), tries });
        self.emit(Event::Geodata);
    }

    /// Use up one of the tries connections have at the failed update. The caller holds
    /// `geodata_lock` and saw that one is left.
    fn take_geodata_try(&self) {
        if let Some(f) = self.geodata_failed.lock().unwrap().as_mut() {
            f.tries = f.tries.saturating_sub(1);
        }
    }

    /// The last routing-data update, if it failed and was for `source`.
    fn geodata_failure(&self, source: &kova_core::options::GeoSource) -> Option<GeodataFailure> {
        self.geodata_failed.lock().unwrap().clone().filter(|f| f.source == *source)
    }

    /// [`Engine::refresh_geodata_files`] for a caller that holds `geodata_lock`.
    async fn refresh_geodata_locked(&self, force: bool) -> Result<crate::geodata::Marker> {
        let source = self.settings().core.geodata;
        let done = self.install_geodata(&source, force, self.fetch_proxy(true)).await;
        self.note_geodata(source, done.is_ok(), true);
        done
    }

    /// Make `source`'s data active, downloaded through `proxy` where it has to be. The
    /// caller holds `geodata_lock` and notes how it went.
    async fn install_geodata(&self, source: &kova_core::options::GeoSource, force: bool, proxy: Option<String>) -> Result<crate::geodata::Marker> {
        let dir = self.paths.cores_dir();
        // The data to put in use: downloaded now, or a current copy.
        let copy = if force {
            crate::geodata::download(&dir, source, proxy.as_deref()).await?;
            crate::geodata::cache_dir(&dir, source)
        } else {
            crate::geodata::fetch_copy(&dir, source, proxy.as_deref()).await?
        };
        let m = if copy == dir {
            crate::geodata::marker(&dir).ok_or_else(|| Error::Other("the routing data could not be read".into()))?
        } else {
            // New data without a list the settings name, and the data in place has,
            // would keep the next connect from starting: the data in place stays.
            let (site, ip) = self.settings().core.rule_categories();
            let (from, at) = (copy, dir.clone());
            let lost = tokio::task::spawn_blocking(move || {
                let site: Vec<&str> = site.iter().map(String::as_str).collect();
                let ip: Vec<&str> = ip.iter().map(String::as_str).collect();
                crate::geodata::lacking(&from, &at, &site, &ip, &[])
            })
            .await
            .expect("geodata check");
            if !lost.is_empty() {
                return Err(Error::Other(format!("{}. The routing data from before stays in use", missing_lists(&lost))));
            }
            crate::geodata::install_downloaded(&dir, source)?
        };
        let rt = self.paths.runtime_dir();
        for home in [rt.join("main").join("mihomo"), rt.join("tester").join("mihomo"), rt.join("check")] {
            if home.exists() {
                self.seed_geodata(&home);
            }
        }
        Ok(m)
    }

    /// Update the routing data now. A connection that was started with other data than
    /// is installed then, or without any, is reloaded so the new data takes effect.
    pub async fn update_geodata(&self) -> Result<crate::geodata::Updated> {
        let dir = self.paths.cores_dir();
        let (marker, installed) = {
            let _one_at_a_time = self.geodata_lock.lock().await;
            let before = crate::geodata::installed(&dir);
            let done = self.refresh_geodata_locked(true).await;
            (done?, crate::geodata::installed(&dir) != before)
        };
        let epoch = self.stop_epoch();
        // Not compared with the data from before this update: what the background refresh
        // installed since the connect isn't loaded either.
        let now = crate::geodata::installed(&dir);
        let reload = self.run.lock().await.as_ref().is_some_and(|r| r.geodata != now);
        if reload {
            self.restart_at(epoch).await?;
        }
        Ok(crate::geodata::Updated { marker, changed: installed || reload })
    }

    /// Whether the background updater should fetch routing data now.
    pub fn geodata_due(&self) -> bool {
        let source = self.settings().core.geodata;
        let failed = self.geodata_failure(&source).map_or(0, |f| f.at);
        self.geodata_due_after(&source, failed)
    }

    /// [`geodata_due_at`] for the installed files; `failed` is 0 to leave a failure aside.
    fn geodata_due_after(&self, source: &kova_core::options::GeoSource, failed: i64) -> bool {
        let dir = self.paths.cores_dir();
        geodata_due_at(source, crate::geodata::marker(&dir).as_ref(), geodata_age(&dir, now()), now(), failed)
    }

    /// Connection `run_id`, made at stop count `epoch`, just came up: when the last update
    /// of the chosen source's routing data failed and the data is still due, try again
    /// through it, once it has stayed up a moment and carries traffic, after any update in
    /// progress. A try that fails ends this: back to the hourly schedule. One cut off,
    /// with the connection or by Kova closing connections, is not such a failure, but all
    /// told a failed update gets only [`GEODATA_TRIES`]. The task is one of the
    /// connection's own (see `Running::tasks`) and ends with it. Like the background
    /// refresh, it doesn't reconnect.
    fn retry_geodata(&self, epoch: u64, run_id: u64) -> JoinHandle<()> {
        let me = self.me.clone();
        tokio::spawn(async move {
            let Some(e) = me.upgrade() else { return };
            loop {
                tokio::time::sleep(Duration::from_millis(e.geodata_settle_ms.load(std::sync::atomic::Ordering::Relaxed))).await;
                let _one_at_a_time = e.geodata_lock.lock().await;
                let source = e.settings().core.geodata;
                if !e.geodata_failure(&source).is_some_and(|f| f.tries > 0) || !e.geodata_due_after(&source, 0) {
                    return;
                }
                // Read before the looks, so it is this connection's port and never a later
                // one's. Without it nothing is tried: that would go direct.
                let Some(proxy) = e.proxy_url() else { return };
                let Some((probe, api)) = e.run.lock().await.as_ref().filter(|r| r.id == run_id).map(|r| (r.probe.clone(), r.api.clone())) else { return };
                let interruptions = || api.as_ref().map_or(0, Mihomo::interruptions);
                let before = interruptions();
                // A connect may go on before Mihomo carries traffic, and a change loaded
                // since may have it closing what comes in again: a try would only fail.
                if let Some(p) = &probe
                    && p.shut().await
                {
                    continue;
                }
                if !e.still_up(epoch, run_id).await {
                    return;
                }
                // Counted before it starts, as one cut off with the connection ends here.
                e.take_geodata_try();
                let done = e.install_geodata(&source, false, Some(proxy)).await;
                if let Err(err) = &done {
                    // Cut off with the connection: the next one goes on.
                    if !e.still_up(epoch, run_id).await {
                        return;
                    }
                    if interruptions() != before {
                        tracing::info!("routing data update after connecting was cut off by a change: {err}");
                        continue;
                    }
                    tracing::warn!("routing data update after connecting failed: {err}");
                }
                e.note_geodata(source, done.is_ok(), false);
                return;
            }
        })
    }

    /// Whether connection `id`, made at stop count `epoch`, is still up: no disconnect
    /// since, still the current one, and none of its cores has ended, which the watchdog
    /// may not have seen yet.
    async fn still_up(&self, epoch: u64, id: u64) -> bool {
        let looked = self.run.lock().await.as_mut().filter(|r| r.id == id).map(|r| r.look());
        let up = match looked {
            Some((None, Some(service))) => service.exited().await.is_none(),
            Some((ended, None)) => ended.is_none(),
            _ => false,
        };
        up && self.stop_epoch() == epoch
    }

    fn note_tun_failure(&self, message: &str) {
        let detail = message.split("error:").nth(1).unwrap_or(message).trim();
        let text = format!("TUN couldn't start ({detail}). Another VPN or proxy app may already be using TUN");
        *self.tun_error.write().unwrap() = Some(text.clone());
        if self.status().running {
            self.set_status(|s| {
                s.tun_active = false;
                s.warning = Some(text);
            });
        }
        self.check_strict_tun();
    }

    fn lift_hold(&self) {
        self.holding.store(false, std::sync::atomic::Ordering::Relaxed);
        self.held_tun.store(false, std::sync::atomic::Ordering::SeqCst);
    }

    /// TUN failed on a connection brought back to have it: it is taken down as a dropped
    /// one, and the hold is back. Called both when TUN fails and when such a connection is
    /// first noted, as either can come last.
    fn check_strict_tun(&self) {
        let id = self.strict_run.load(std::sync::atomic::Ordering::SeqCst);
        let Some(why) = self.tun_error.read().unwrap().clone() else { return };
        if id == 0 || !self.settings().kill_switch {
            return;
        }
        let Some(engine) = self.me.upgrade() else { return };
        tokio::spawn(async move { engine.drop_run(id, why).await });
    }

    fn log_sink(&self, quiet: bool) -> LineSink {
        let me = self.me.clone();
        Arc::new(move |core: &str, line: &str| {
            if quiet {
                return;
            }
            if let Some(e) = me.upgrade() {
                let (level, message) = parse_log(core, line);
                // Kova's own questions about a route are not the user's traffic.
                if core == "mihomo" && e.asked.owns(&message) {
                    return;
                }
                if core == "mihomo" && message.contains("TUN listening error") {
                    e.note_tun_failure(&message);
                }
                e.emit(Event::Log { source: core.to_string(), level, message });
            }
        })
    }

    async fn launch(&self, purpose: Purpose, mut opts: RuntimeOptions) -> Result<(Running, Plan)> {
        opts = opts.without_rule_metadata();
        let (profile, body, nodes) = self.active()?;
        let cores_dir = self.paths.cores_dir();
        let sub = if purpose == Purpose::Tester { "tester" } else { "main" };
        let run_dir = self.paths.runtime_dir().join(sub);
        std::fs::create_dir_all(&run_dir)?;
        let quiet = purpose == Purpose::Tester;
        // As the user has them, before this run's own values go in.
        let settings = opts.clone();
        opts.stall_port = None;
        opts.stall_global_port = None;
        opts.stall_password.clear();
        opts.rule_profile = profile.id.clone();
        opts.own_profile = is_own(&profile);
        opts.approved_xray_authorities = self.approved_xray_body(&profile, &body);
        // Internal ports are picked fresh each run so they can't collide with other clients
        // (Clash Verge also defaults its controller to 9097) or with a leftover core.
        // Xray can also use the three ports above the configured proxy port.
        let mut reserved = (opts.mixed_port..=opts.mixed_port.saturating_add(3)).collect();
        let mut next_port = || launch_port(&mut reserved);
        opts.controller_port = next_port()?;
        opts.xray_metrics_port = next_port()?;
        let mut warning = None;
        if quiet {
            // Only latency tests use it: servers without rules or routing data start fastest.
            opts.mixed_port = next_port()?;
            opts.tun.enabled = false;
            opts.mode = Mode::Global;
            opts.without_geodata = true;
            opts.presets.clear();
            opts.custom_rules.clear();
            opts.apply_rules_to_clash_profiles = false;
            opts.smart_routing = false;
        } else {
            port_available(opts.listen_addr(), opts.mixed_port)?;
            *self.tun_error.write().unwrap() = None;
            // No routing data yet (a first start). Where GitHub can't be reached, waiting
            // for it would mean never connecting: connect without it instead, and fetch it
            // through the connection (see `start`).
            if !self.has_geodata() {
                let direct = tokio::time::timeout(Duration::from_secs(20), self.refresh_geodata_files(false)).await;
                if !matches!(direct, Ok(Ok(_))) {
                    opts.without_geodata = true;
                    warning = Some("Connected without the routing data, which couldn't be downloaded directly; getting it through the server".to_string());
                }
            }
            if !opts.without_geodata {
                // What is installed lacks a list and is not the chosen source's, which
                // couldn't be downloaded before: it may be reachable now.
                if self.check_geodata(&opts).await.is_err() && !self.has_geodata_of(&opts.geodata) {
                    let _ = tokio::time::timeout(Duration::from_secs(20), self.refresh_geodata_files(false)).await;
                }
                self.check_geodata(&opts).await?;
            }
        }

        let core = effective_core(profile.core);
        let mut plan = if profile.format == Format::Clash && core != CorePreference::Xray {
            Plan { front: CoreKind::Mihomo, bridged: Vec::new(), dropped: Vec::new(), shoes: Vec::new() }
        } else {
            compat::plan(&nodes, core)
        };
        // Testing always runs through Mihomo, which can measure every node it runs.
        if quiet && plan.front == CoreKind::Xray {
            plan = compat::plan(&nodes, CorePreference::Auto);
        }
        if !quiet && plan.front == CoreKind::Mihomo {
            proxy_udp_available(opts.allow_lan, opts.mixed_port)?;
        }
        // Before the servers of a helper core missing here are left out of it.
        let planned = plan.clone();
        let xray_bin = cores::binary_path(&cores_dir, CoreKind::Xray);
        // An Xray from before Finalmask (kept from an older Kova) gets Anti-DPI the old way.
        if opts.anti_dpi && xray_bin.exists() {
            let dir = cores_dir.clone();
            let version = tokio::task::spawn_blocking(move || cores::installed_version(&dir, CoreKind::Xray)).await.ok().flatten();
            opts.xray_legacy_masks = gen_xray::legacy_masks(version.as_deref());
        }
        #[allow(unused_mut)]
        let mut mihomo_bin = cores::binary_path(&cores_dir, CoreKind::Mihomo);
        // Mihomo is the Linux copy with network rights: it needs the same care as one
        // running with root rights.
        #[allow(unused_mut)]
        let mut has_net_rights = false;
        let asset_env: [(&str, &Path); 1] = [("XRAY_LOCATION_ASSET", cores_dir.as_path())];

        if plan.front == CoreKind::Xray {
            require_usable_server(&nodes, &plan)?;
            if opts.tun.enabled {
                opts.tun.enabled = false;
                warning = Some("TUN mode needs the Mihomo core; this profile runs on Xray only".to_string());
            }
            if !quiet {
                let socks = opts.mixed_port.checked_add(1).ok_or_else(|| Error::Other("Xray profiles also use the port above the proxy port; choose a proxy port below 65535".into()))?;
                port_available("127.0.0.1", socks)?;
                if opts.allow_lan {
                    let (http_lan, socks_lan) = gen_xray::lan_ports(&opts).ok_or_else(|| Error::Other("Sharing an Xray profile with the network uses the three ports above the proxy port; choose a lower proxy port".into()))?;
                    port_available("0.0.0.0", http_lan)?;
                    port_available("0.0.0.0", socks_lan)?;
                }
            }
            let selection = match saved_server(&self.settings(), &profile.id)
                .filter(|name| name != AUTO && name != FALLBACK && nodes.iter().any(|n| n.name == *name)) {
                Some(n) => Selection::Node(n),
                None => Selection::Auto,
            };
            opts.cert_pins = cert_pins(nodes.iter(), opts.anti_dpi).await;
            let cfg = run_dir.join("xray.json");
            std::fs::write(&cfg, gen_xray::full(&nodes, &selection, &opts))?;
            let c = cfg.to_string_lossy().to_string();
            let geodata = geodata_loaded(&cores_dir, &opts);
            check_config(&xray_bin, &["run", "-test", "-c", &c], &run_dir, &asset_env).await?;
            let mut front = CoreProcess::spawn("xray", &xray_bin, &["run", "-c", &c], &run_dir, &asset_env, self.log_sink(quiet))?;
            tokio::time::sleep(Duration::from_millis(400)).await;
            if let Some(msg) = front.exited() {
                return Err(Error::Core(msg));
            }
            let mut r = Running {
                id: next_run_id(),
                front: Front::Local(front),
                front_kind: CoreKind::Xray,
                sidecar: None,
                shoes: None,
                protected_programs: Vec::new(),
                tasks: Vec::new(),
                api: None,
                nodes,
                clash: None,
                live: None,
                known: Default::default(),
                metrics_port: opts.xray_metrics_port,
                main_group: PROXY.into(),
                stall: None,
                tun_active: false,
                warning,
                probe: None,
                geodata,
                ended: false,
                unheard: false,
            };
            if !quiet {
                r.tasks.push(self.spawn_xray_metrics(opts.xray_metrics_port));
                r.tasks.push(self.spawn_watchdog());
            }
            return Ok((r, plan));
        }

        // Mihomo in front, with an Xray sidecar for nodes only Xray can run.
        // A reconnect, or a connect, while the kill switch holds for a connection with TUN.
        #[cfg_attr(target_os = "android", allow(unused_variables))]
        let held_tun = self.held_tun.load(std::sync::atomic::Ordering::SeqCst);
        // TUN needs elevated rights. Without them, Mihomo runs inside the Kova service.
        // Only Windows switches to the service on its own; elsewhere this stays as set here.
        #[cfg_attr(not(windows), allow(unused_mut))]
        let mut via_service = !quiet && std::env::var_os("KOVA_FORCE_SERVICE").is_some();
        // Android: TUN is the VPN interface the system gave Kova, which needs no rights.
        let tun_fd = if quiet { None } else { *self.tun_fd.lock().unwrap() };
        if cfg!(target_os = "android") {
            opts.tun.enabled = tun_fd.is_some();
        }
        if let Some(fd) = tun_fd {
            opts.tun.enabled = true;
            opts.tun_fd = Some(fd);
            for d in self.network_dns.read().unwrap().iter() {
                let d = if d.contains(':') { format!("[{d}]") } else { d.clone() };
                if !opts.dns.direct_nameservers.contains(&d) {
                    opts.dns.direct_nameservers.push(d);
                }
            }
        } else if opts.tun.enabled && !crate::process::is_elevated() {
            #[cfg(target_os = "linux")]
            match crate::tun_linux::granted() {
                // The copy of Mihomo with network rights runs TUN.
                Some(granted) if !quiet => {
                    mihomo_bin = granted;
                    has_net_rights = true;
                }
                _ => {
                    opts.tun.enabled = false;
                    warning = Some(without_tun("TUN mode needs network rights once. Allow them in Settings, TUN mode".into(), true, held_tun)?);
                }
            }
            #[cfg(target_os = "macos")]
            {
                opts.tun.enabled = false;
                warning = Some(without_tun("TUN mode on macOS needs Kova to run as administrator for now".into(), true, held_tun)?);
            }
            // An installed service that is stopped is started here; a latency test
            // (`quiet`) has no use for it.
            #[cfg(windows)]
            match if quiet { Err(crate::service::NOT_INSTALLED.to_string()) } else { crate::service::ensure_running().await } {
                Ok(()) => via_service = true,
                Err(why) => {
                    // A service that is installed and can't be used is not passed over:
                    // any program can hold the stopped service's pipe, and the traffic
                    // asked into the tunnel would go direct.
                    let optional = why == crate::service::NOT_INSTALLED;
                    warning = Some(without_tun(why, optional, held_tun)?);
                    opts.tun.enabled = false;
                }
            }
        }
        let main_group = if profile.format == Format::Clash { gen_mihomo::main_group_of(&body) } else { PROXY.to_string() };
        let mut bridges = Bridges::new();
        let mut sidecar = None;
        // Anti-DPI (beta) runs in the same Xray, which then starts even with nothing to bridge.
        // Latency tests while disconnected (`quiet`) use it too, so they match a connection.
        let anti_dpi = opts.anti_dpi;
        if anti_dpi && !xray_bin.exists() {
            warning.get_or_insert_with(|| "Anti-DPI needs the Xray core. Install it in Settings, Cores".to_string());
        }
        if plan.needs_sidecar() || (anti_dpi && xray_bin.exists()) {
            if !xray_bin.exists() {
                for b in std::mem::take(&mut plan.bridged) {
                    plan.dropped.push((b, "needs Xray, which is not installed".into()));
                }
            } else {
                let bridged: Vec<(&Node, u16)> = nodes.iter().filter(|n| plan.bridged.contains(&n.name)).map(|n| Ok((n, next_port()?))).collect::<Result<_>>()?;
                for (n, port) in &bridged {
                    bridges.insert(n.name.clone(), *port);
                }
                if anti_dpi {
                    opts.anti_dpi_port = Some(next_port()?);
                }
                // In TUN mode Xray's own connections to the servers would be captured and
                // routed back into it, and TUN would also undo Anti-DPI's small pieces.
                // Exempt them by process (rule mode) and by destination address (all modes,
                // rules or not). With Anti-DPI Xray connects to every server.
                opts.bypass_processes = vec![cores::binary_name(CoreKind::Xray).to_string()];
                // On Android Kova's own traffic, Xray's included, is outside the VPN already.
                if opts.tun.enabled && opts.tun_fd.is_none() {
                    opts.tun_exclude = if anti_dpi {
                        resolve_servers(nodes.iter().map(|n| (n.server.as_str(), n.port))).await
                    } else {
                        resolve_servers(bridged.iter().map(|(n, _)| (n.server.as_str(), n.port))).await
                    };
                }
                opts.cert_pins = cert_pins(bridged.iter().map(|(n, _)| *n), anti_dpi).await;
                let cfg = run_dir.join("xray-sidecar.json");
                std::fs::write(&cfg, gen_xray::sidecar(&bridged, &opts))?;
                let c = cfg.to_string_lossy().to_string();
                let mut proc = CoreProcess::spawn("xray", &xray_bin, &["run", "-c", &c], &run_dir, &asset_env, self.log_sink(quiet))?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Some(msg) = proc.exited() {
                    return Err(Error::Core(msg));
                }
                sidecar = Some(proc);
            }
        }

        // Shoes runs what neither Mihomo nor Xray can (NaiveProxy), each server on a local
        // SOCKS port like the Xray bridge. It is fetched the first time a profile needs it.
        let mut shoes = None;
        if !plan.shoes.is_empty() {
            let shoes_bin = cores::binary_path(&cores_dir, CoreKind::Shoes);
            let mut install_failure: Option<String> = None;
            if !shoes_bin.exists() && !quiet && cores::available(CoreKind::Shoes) {
                // No proxy: nothing is connected yet, so Kova's own proxy port doesn't exist.
                // The cap keeps a blocked GitHub from holding "Connecting" for minutes; the
                // future is dropped with the connect when Disconnect cancels it.
                let install = cores::install_pinned_via_with(&cores_dir, CoreKind::Shoes, None, crate::fetch::BigLimits::QUICK);
                match tokio::time::timeout(Duration::from_secs(150), install).await {
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => {
                        tracing::warn!("could not install Shoes: {e}");
                        install_failure = Some(e.to_string());
                    }
                    Err(_) => {
                        tracing::warn!("could not install Shoes: the download took too long");
                        install_failure = Some("the download took too long".into());
                    }
                }
            }
            if !shoes_bin.exists() {
                let why = shoes_drop_reason(cores::available(CoreKind::Shoes), install_failure.as_deref());
                for n in std::mem::take(&mut plan.shoes) {
                    plan.dropped.push((n, why.clone()));
                }
            } else {
                let served: Vec<(&Node, u16)> = nodes.iter().filter(|n| plan.shoes.contains(&n.name)).map(|n| Ok((n, next_port()?))).collect::<Result<_>>()?;
                for (n, port) in &served {
                    bridges.insert(n.name.clone(), *port);
                }
                // In TUN mode Shoes' own connections to the servers must not loop back in.
                opts.bypass_processes.push(cores::binary_name(CoreKind::Shoes).to_string());
                if opts.tun.enabled && opts.tun_fd.is_none() {
                    opts.tun_exclude.extend(resolve_servers(served.iter().map(|(n, _)| (n.server.as_str(), n.port))).await);
                }
                let cfg = run_dir.join("shoes.yaml");
                std::fs::write(&cfg, kova_core::gen_shoes::config(&served, &opts))?;
                let c = cfg.to_string_lossy().to_string();
                let mut proc = CoreProcess::spawn("shoes", &shoes_bin, &["--no-reload", &c], &run_dir, &[], self.log_sink(quiet))?;
                tokio::time::sleep(Duration::from_millis(250)).await;
                if let Some(msg) = proc.exited() {
                    return Err(Error::Core(msg));
                }
                shoes = Some(proc);
            }
        }

        // Smart routing needs Kova's rules in the config; an imported Clash profile has
        // them only when the user applies them.
        if !quiet && opts.smart_routing && (profile.format != Format::Clash || opts.apply_rules_to_clash_profiles) {
            let lists_url = self.smart.lists_url().await?;
            // A subscription's own rules exist only in an imported Clash profile.
            let profile_rules = opts.smart_profile_rules && profile.format == Format::Clash;
            let scope = gen_mihomo::smart_scope(&opts, profile_rules);
            let password = opts.local_password.clone();
            opts.smart = Some(SmartRuntime { lists_url, direct_port: next_port()?, proxy_port: next_port()?, password, scope });
        }
        // To tell when Mihomo carries traffic. A latency test sends none through it. Its
        // port is none of those chosen above, which nothing listens on yet.
        let mut chosen: Vec<u16> = reserved.into_iter().collect();
        let stall = if !quiet && opts.switch_on_stall {
            Some(switching::Listeners::allocate(&mut opts, &main_group, &mut chosen)?)
        } else {
            None
        };
        let probe = if quiet { None } else { ready::Probe::new(&chosen).await.map(Arc::new) };
        opts.ready_tunnel = probe.as_ref().map(|p| p.tunnel());
        let home = run_dir.join("mihomo");
        std::fs::create_dir_all(&home)?;
        // Also for the service's Mihomo, which has a copy of the data of its own.
        let geodata = geodata_loaded(&cores_dir, &opts);
        self.seed_geodata(&home);
        if let Some(root) = self.paths.cores_dir().parent().filter(|_| !quiet) {
            for message in crate::geodata::usage_report(root) {
                self.emit(Event::Log { source: "kova".into(), level: "info".into(), message });
            }
        }
        let mut provider_files = Vec::new();
        let mut localized = String::new();
        let mut clash = None;
        if profile.format == Format::Clash {
            let (sub_url, via_proxy) = match &profile.source {
                Source::Remote { url, via_proxy, .. } => (Some(url.as_str()), *via_proxy),
                _ => (None, false),
            };
            (localized, provider_files) = self.localize_providers(&body, &home, ProviderRoute::Connect { via_proxy }, sub_url).await;
            clash = runs_clash_config(&profile).then(|| ClashContent::of(&localized, &provider_files));
            self.report_left_out_authorities(&body, &opts);
        }
        // Kova itself has administrator or root rights (TUN on macOS, or started that
        // way), or the Mihomo it starts has network rights (the Linux TUN copy): its
        // config, which a subscription may have written, gets the care the Kova service
        // gives every config.
        let sanitize = !via_service && (crate::process::is_elevated() || has_net_rights);
        let yaml = mihomo_config(profile.format, &localized, &nodes, &plan, &bridges, &opts, sanitize)?;
        let cfg = home.join("config.yaml");
        std::fs::write(&cfg, &yaml)?;
        let known = lookup::Known::of(&opts, (profile.format == Format::Clash).then_some(localized.as_str()));
        // What a live reload needs. Not on Android, nor for a run without the routing
        // data, which reconnects once it has it.
        let live = (!quiet && !cfg!(target_os = "android") && opts.tun_fd.is_none() && !opts.without_geodata).then(|| Live {
            settings,
            opts: opts.clone(),
            profile: profile.clone(),
            body: body.clone(),
            localized,
            files: provider_files.clone(),
            planned,
            plan: plan.clone(),
            bridges: bridges.clone(),
            config: yaml.clone(),
            sanitize,
            home: home.clone(),
            learner: None,
        });
        let (h, c) = (home.to_string_lossy().to_string(), cfg.to_string_lossy().to_string());
        let mut log_poller = None;
        // Ends the log poller if this launch is dropped half way (a cancelled connect).
        let mut poller_guard = AbortOnDrop(None);
        let mut front = if via_service {
            use crate::service::{Request, call_on_demand};
            // Only show log lines from this run. The service may have stopped itself
            // while the sidecars above were being fetched: both requests start it again.
            let since = call_on_demand(&Request::Status, Duration::from_secs(5)).await?.log_seq;
            let tail = Arc::new(std::sync::Mutex::new(Vec::new()));
            log_poller = Some(self.spawn_service_logs(since, tail.clone()));
            poller_guard.0 = log_poller.as_ref().map(|p| p.abort_handle());
            // The first start may download Mihomo and the routing data into the service.
            let start = Request::Start { config: yaml, geodata: opts.geodata.clone(), owner_pid: std::process::id(), files: provider_files };
            self.service_started.store(true, std::sync::atomic::Ordering::Relaxed);
            if let Err(e) = call_on_demand(&start, Duration::from_secs(600)).await {
                if let Some(p) = log_poller {
                    p.abort();
                }
                // The service may have started Mihomo after our timeout; don't leave it
                // capturing traffic while Kova reports a failure.
                crate::service::stop_remote().await;
                if let Some(s) = sidecar {
                    s.stop().await;
                }
                return Err(e);
            }
            Front::Service(crate::service::RemoteCore::new(tail))
        } else {
            Front::Local(CoreProcess::spawn_with_fd("mihomo", &mihomo_bin, &["-d", &h, "-f", &c], &home, &[], self.log_sink(quiet), opts.tun_fd)?)
        };
        let api = Mihomo::new(opts.controller_port, &opts.secret);
        let deadline = tokio::time::Instant::now() + Duration::from_secs(if via_service { 60 } else { 30 });
        // Set once the controller answers and the proxy port is open.
        let mut waiting: Option<ready::Wait> = None;
        let mut late = false;
        let (mut ended, mut unheard) = (false, false);
        loop {
            match front.state().await {
                CoreState::Running => unheard = false,
                // One that had begun to serve is a connection that dropped, not a connect
                // that failed: the connect is finished, and the watchdog takes it down as
                // dropped, which the kill switch holds.
                CoreState::Stopped(_) if waiting.is_some() => {
                    ended = true;
                    break;
                }
                // No word from the service says nothing about its core: the wait goes on.
                CoreState::NoAnswer(_) if waiting.is_some() => unheard = true,
                CoreState::Stopped(msg) | CoreState::NoAnswer(msg) => {
                    if let Some(p) = &log_poller {
                        p.abort();
                    }
                    if via_service {
                        crate::service::stop_remote().await;
                    }
                    if let Some(s) = sidecar {
                        s.stop().await;
                    }
                    return Err(Error::Core(msg));
                }
            }
            // The controller answers before the proxy port is open, and Mihomo runs on
            // when it can't open that one (taken since it was looked at). The tester's
            // is not used.
            if waiting.is_none() && api.version().await.is_ok() && (quiet || accepts(opts.mixed_port).await) {
                waiting = Some(ready::Wait::new(self.ready_wait()));
            }
            // Open, but until it has its providers Mihomo closes what comes in. From
            // here on the connect does not fail for taking long.
            if let Some(wait) = &mut waiting {
                let Some(probe) = &probe else { break };
                match wait.look(probe).await {
                    Some(ready::Waited::Carries) => break,
                    Some(without) => {
                        // It may have ended during that last look.
                        let state = front.state().await;
                        ended = matches!(state, CoreState::Stopped(_));
                        unheard = matches!(state, CoreState::NoAnswer(_));
                        if !ended {
                            if without == ready::Waited::TooLong {
                                late = true;
                            } else {
                                self.emit(Event::Log { source: "kova".into(), level: "info".into(), message: "Mihomo did not open the port Kova checks it through; going on without that check".into() });
                            }
                        }
                        break;
                    }
                    None => {}
                }
            } else if tokio::time::Instant::now() > deadline {
                let msg = front.last_error();
                front.stop().await;
                if let Some(p) = &log_poller {
                    p.abort();
                }
                if let Some(s) = sidecar {
                    s.stop().await;
                }
                return Err(Error::Core(format!("Mihomo did not start in time. {msg}")));
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
        poller_guard.0 = None;
        if late {
            self.warn_not_ready(&mut warning);
        }
        let mut r = Running {
            id: next_run_id(),
            front,
            front_kind: CoreKind::Mihomo,
            sidecar,
            shoes,
            protected_programs: opts.bypass_processes,
            tasks: Vec::new(),
            api: Some(api.clone()),
            nodes,
            clash,
            live: live.map(Box::new),
            known,
            metrics_port: 0,
            main_group,
            stall,
            tun_active: opts.tun.enabled,
            warning,
            probe: probe.clone(),
            geodata,
            ended,
            unheard,
        };
        r.tasks.extend(log_poller);
        if !quiet {
            if let Some(sm) = opts.smart.clone() {
                let task = self.spawn_learner(api.clone(), sm);
                if let Some(live) = &mut r.live {
                    live.learner = Some(task.abort_handle());
                }
                r.tasks.push(task);
            }
            if !ended {
                r.tasks.extend(self.spawn_history(r.id, api.clone()));
            }
            r.tasks.push(self.spawn_mihomo_streams(api));
            r.tasks.push(self.spawn_watchdog());
            if let Some(probe) = probe.filter(|_| late) {
                r.tasks.push(self.watch_not_ready(r.id, probe));
            }
        }
        Ok((r, plan))
    }

    fn spawn_learner(&self, api: Mihomo, sm: SmartRuntime) -> JoinHandle<()> {
        use crate::smart::Hooks;
        let (me, me2, me3, me4, me5) = (self.me.clone(), self.me.clone(), self.me.clone(), self.me.clone(), self.me.clone());
        let hooks = Hooks {
            asked: Box::new(move |line| me5.upgrade().is_some_and(|e| e.asked.owns(line))),
            quiet: Box::new(move || me4.upgrade().is_some_and(|e| e.quiet.load(std::sync::atomic::Ordering::Relaxed))),
            active: Box::new(move || me.upgrade().is_some_and(|e| {
                let c = e.settings().core;
                c.smart_routing && c.mode == Mode::Rule
            })),
            learned: Box::new(move |l| {
                if let Some(e) = me2.upgrade() {
                    let how = match l.route {
                        kova_core::smart::Route::Proxy => "now goes through the proxy",
                        kova_core::smart::Route::Direct => "now goes direct",
                    };
                    e.emit(Event::Log { source: "kova".into(), level: "info".into(), message: format!("smart routing: {} failed on its usual path ({}), {how}", l.domain, l.reason) });
                    e.emit(Event::Learned { domain: l.domain.clone(), route: l.route, reason: l.reason.clone() });
                }
            }),
            suggested: Box::new(move |s| {
                if let Some(e) = me3.upgrade() {
                    e.emit(Event::Log { source: "kova".into(), level: "info".into(), message: format!("smart routing: {} fails on the route {} chose ({}); suggesting an exception", s.domain, s.rule, s.reason) });
                    e.emit(Event::Suggested { domain: s.domain.clone(), route: s.route, rule: s.rule.clone(), origin: s.origin });
                }
            }),
        };
        tokio::spawn(crate::smart::learn(self.smart.clone(), api, sm, hooks))
    }

    // ------------------------------------------------------------------ smart routing

    /// Sites smart routing learned, newest first.
    pub fn learned_sites(&self) -> Vec<kova_core::smart::Learned> {
        self.smart.list()
    }

    pub async fn forget_learned(&self, domain: &str) -> Result<()> {
        self.smart.forget(domain);
        self.refresh_learned().await;
        Ok(())
    }

    pub async fn clear_learned(&self) -> Result<()> {
        self.smart.clear();
        self.refresh_learned().await;
        Ok(())
    }

    /// Turn a learned site into a rule of the user's own, so it never expires.
    pub async fn keep_learned(&self, domain: &str) -> Result<()> {
        let l = self.smart.get(domain).ok_or_else(|| Error::Other(format!("{domain} is not in the learned list")))?;
        let target = match l.route {
            kova_core::smart::Route::Proxy => PROXY,
            kova_core::smart::Route::Direct => "DIRECT",
        };
        let mut rule = match kova_core::smart::parse_ip(&l.domain) {
            Some(std::net::IpAddr::V4(ip)) => Rule::new(RuleKind::IpCidr, format!("{ip}/32"), target),
            Some(std::net::IpAddr::V6(ip)) => Rule::new(RuleKind::IpCidr, format!("{ip}/128"), target),
            None => Rule::new(RuleKind::DomainSuffix, l.domain.clone(), target),
        };
        self.smart.forget(domain);
        self.apply_settings(move |s| {
            remove_replaced_rules(&mut s.core.custom_rules, &mut rule);
            // On top, like every new rule.
            s.core.custom_rules.insert(0, rule);
        })
        .await
    }

    pub fn smart_suggestions(&self) -> Vec<crate::smart::ShownSuggestion> {
        let rules = self.settings().core.custom_rules;
        let shown = |s: kova_core::smart::Suggestion| {
            let own = s.origin == kova_core::smart::Origin::User;
            let user_rule = rules.iter().find(|r| own && !r.disabled && r.log_key() == s.rule).cloned();
            crate::smart::ShownSuggestion { suggestion: s, user_rule }
        };
        self.smart.suggestions().into_iter().map(shown).collect()
    }

    pub fn dismiss_suggestion(&self, domain: &str) {
        self.smart.dismiss_suggestion(domain);
    }

    /// Apply a suggestion: an exception for the site, placed right above the user's rule
    /// it is an exception to (or first, for a preset's or the subscription's rule).
    pub async fn accept_suggestion(&self, domain: &str) -> Result<()> {
        let s = self.smart.take_suggestion(domain).ok_or_else(|| Error::Other(format!("there is no suggestion for {domain}")))?;
        let target = match s.route {
            kova_core::smart::Route::Proxy => PROXY,
            kova_core::smart::Route::Direct => "DIRECT",
        };
        let mut rule = match kova_core::smart::parse_ip(&s.domain) {
            Some(std::net::IpAddr::V4(ip)) => Rule::new(RuleKind::IpCidr, format!("{ip}/32"), target),
            Some(std::net::IpAddr::V6(ip)) => Rule::new(RuleKind::IpCidr, format!("{ip}/128"), target),
            None => Rule::new(RuleKind::DomainSuffix, s.domain.clone(), target),
        };
        self.apply_settings(move |settings| {
            let rules = &mut settings.core.custom_rules;
            remove_replaced_rules(rules, &mut rule);
            let at = rules.iter().position(|r| !r.disabled && r.log_key() == s.rule).unwrap_or(0);
            rules.insert(at, rule);
        })
        .await
    }

    /// Make the running core pick up a changed learned list.
    async fn refresh_learned(&self) {
        let api = self.run.lock().await.as_ref().and_then(|r| r.api.clone());
        if let Some(api) = api
            && self.settings().core.smart_routing {
                crate::smart::refresh(&api).await;
            }
    }

    /// Relay Mihomo's log lines from the service into the normal log stream.
    fn spawn_service_logs(&self, mut since: u64, tail: Arc<std::sync::Mutex<Vec<String>>>) -> JoinHandle<()> {
        let sink = self.log_sink(false);
        tokio::spawn(async move {
            use crate::service::{Request, call};
            loop {
                if let Ok(r) = call(&Request::Logs { since }, Duration::from_secs(5)).await {
                    for (n, line) in r.lines {
                        since = n;
                        {
                            let mut t = tail.lock().unwrap();
                            t.push(line.clone());
                            if t.len() > 40 {
                                t.remove(0);
                            }
                        }
                        sink("mihomo", &line);
                    }
                }
                tokio::time::sleep(Duration::from_millis(700)).await;
            }
        })
    }

    fn spawn_mihomo_streams(&self, api: Mihomo) -> JoinHandle<()> {
        let me = self.me.clone();
        tokio::spawn(async move {
            let traffic = {
                let me = me.clone();
                let api = api.clone();
                async move {
                    let (mut up_total, mut down_total) = (0u64, 0u64);
                    loop {
                        let _ = api
                            .stream("/traffic", |v| {
                                let up = v["up"].as_u64().unwrap_or(0);
                                let down = v["down"].as_u64().unwrap_or(0);
                                up_total = v["upTotal"].as_u64().unwrap_or(up_total.saturating_add(up));
                                down_total = v["downTotal"].as_u64().unwrap_or(down_total.saturating_add(down));
                                match me.upgrade() {
                                    Some(e) => {
                                        e.emit(Event::Traffic { up, down, up_total, down_total });
                                        true
                                    }
                                    None => false,
                                }
                            })
                            .await;
                        tokio::time::sleep(Duration::from_secs(1)).await;
                    }
                }
            };
            let memory = async move {
                loop {
                    let _ = api
                        .stream("/memory", |v| match me.upgrade() {
                            Some(e) => {
                                e.emit(Event::Memory { bytes: v["inuse"].as_u64().unwrap_or(0) });
                                true
                            }
                            None => false,
                        })
                        .await;
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            };
            tokio::join!(traffic, memory);
        })
    }

    fn spawn_xray_metrics(&self, port: u16) -> JoinHandle<()> {
        let me = self.me.clone();
        tokio::spawn(async move {
            let http = fetch::builder().no_proxy().timeout(Duration::from_secs(2)).build().expect("client");
            let url = format!("http://127.0.0.1:{port}/debug/vars");
            let (mut last_up, mut last_down) = (None::<u64>, None::<u64>);
            loop {
                tokio::time::sleep(Duration::from_secs(1)).await;
                let Some(engine) = me.upgrade() else { return };
                let Ok(v) = http.get(&url).send().await else { continue };
                let Ok(v) = v.json::<serde_json::Value>().await else { continue };
                let sum = |dir: &str| -> u64 {
                    v["stats"]["inbound"].as_object().map(|m| m.values().map(|x| x[dir].as_u64().unwrap_or(0)).fold(0u64, u64::saturating_add)).unwrap_or(0)
                };
                let (up_total, down_total) = (sum("uplink"), sum("downlink"));
                let up = last_up.map(|l| up_total.saturating_sub(l)).unwrap_or(0);
                let down = last_down.map(|l| down_total.saturating_sub(l)).unwrap_or(0);
                last_up = Some(up_total);
                last_down = Some(down_total);
                engine.emit(Event::Traffic { up, down, up_total, down_total });
                if let Some(obs) = v["observatory"].as_object() {
                    let delays = obs.iter().map(|(k, o)| (gen_xray::node_of_tag(k).to_string(), o["delay"].as_u64().filter(|_| o["alive"].as_bool().unwrap_or(false)).map(|d| d as u32))).collect::<HashMap<_, _>>();
                    engine.delays.write().unwrap().extend(delays.clone());
                }
            }
        })
    }

    /// Notices a core that died on its own and cleans up after it.
    fn spawn_watchdog(&self) -> JoinHandle<()> {
        let me = self.me.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(2)).await;
                let Some(engine) = me.upgrade() else { return };
                let (id, (local, remote)) = {
                    let mut guard = engine.run.lock().await;
                    let Some(r) = guard.as_mut() else { return };
                    (r.id, r.look())
                };
                let died = match (local, remote) {
                    (Some(m), _) => Some(m),
                    (None, Some(s)) => s.exited().await,
                    (None, None) => None,
                };
                if let Some(msg) = died {
                    // Shutdown aborts the watchdog along with the other tasks for this run.
                    tokio::spawn(async move { engine.drop_run(id, msg).await });
                    return;
                }
            }
        })
    }

    /// Connection `id` dropped, for `why`: clean up after it, and with the kill switch
    /// bring it back. Nothing to do when it is no longer the current one.
    async fn drop_run(&self, id: u64, why: String) {
        if let Some(dropped) = self.take_down(id, why).await {
            self.reconnect_after_drop(dropped).await;
        }
    }

    /// The cleaning up of `drop_run`. `Some` when the kill switch is to bring it back.
    async fn take_down(&self, id: u64, why: String) -> Option<Dropped> {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};
        let mut guard = self.run.lock().await;
        // A disconnect or reconnect can win the lock and take this run first.
        if guard.as_ref().map(|r| r.id) != Some(id) {
            return None;
        }
        let r = guard.take()?;
        // Background checks outlive the watchdog and own a clone of the old API.
        self.invalidate_node_checks();
        let settings = self.settings();
        let kill_switch = settings.kill_switch;
        // One brought back with TUN counts as having had it, also when that is what failed.
        let strict = self.strict_run.swap(0, SeqCst) == id;
        let tun_failed = self.tun_error.read().unwrap().is_some();
        let had_tun = r.tun_active && (strict || !tun_failed);
        // A TUN that keeps failing is not tried for ever.
        let losses = if strict && tun_failed {
            self.tun_losses.fetch_add(1, SeqCst) + 1
        } else {
            self.tun_losses.store(0, SeqCst);
            0
        };
        self.held_tun.store(kill_switch && had_tun, SeqCst);
        self.holding.store(kill_switch, Relaxed);
        if kill_switch {
            // End an isolated probe before tearing down the core and its TUN routes.
            drop(self.pause_udp(udp::Interruption::KillSwitch).await);
        }
        let seq = self.drops.fetch_add(1, SeqCst) + 1;
        let hold_requested = kill_switch && settings.system_proxy;
        let port = self.status().mixed_port;
        let held_port = (hold_requested && self.proxy_holds(port)).then_some(port);
        if !hold_requested {
            let _ = self.release_proxy();
        }
        r.shutdown().await;
        self.set_status(|s| {
            s.running = false;
            s.busy = false;
            s.core = None;
            s.sidecar = false;
            s.since = None;
            s.tun_active = false;
            s.error = Some(why);
        });
        self.emit(Event::Traffic { up: 0, down: 0, up_total: 0, down_total: 0 });
        drop(guard);
        let waits = &RECONNECT_WAITS[losses.min(RECONNECT_WAITS.len())..];
        kill_switch.then_some(Dropped { port: held_port, waits, seq })
    }

    /// The kill switch: try to bring the connection back a few times while apps stay
    /// offline. Stops as soon as the user disconnects (which lifts the hold).
    async fn reconnect_after_drop(&self, dropped: Dropped) {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};
        let Dropped { port: held_port, waits, seq } = dropped;
        let mut kept_proxy = held_port.is_some();
        for &wait in waits {
            tokio::time::sleep(Duration::from_secs(wait)).await;
            // The count first: a disconnect after this makes the start give up.
            let epoch = self.stop_epoch();
            if !self.holding.load(Relaxed) || self.status().running || self.drops.load(SeqCst) != seq {
                return;
            }
            kept_proxy &= held_port.is_some_and(|port| self.proxy_holds(port));
            // A start cancelled by a disconnect also returns Ok, with nothing running.
            if self.start_at(epoch).await.is_ok() && self.status().running {
                let text = if kept_proxy {
                    "The connection dropped and is back; the kill switch kept apps offline meanwhile"
                } else {
                    "The connection dropped and is back"
                };
                self.emit(Event::Notice { text: text.into() });
                return;
            }
        }
        if !self.holding.load(Relaxed) || self.drops.load(SeqCst) != seq {
            return;
        }
        // Still leading to Kova's port, also when edited meanwhile: the hold stays, and
        // only the user lifts it.
        if held_port.is_some_and(|port| self.proxy_holds(port)) {
            self.set_status(|s| s.error = Some("The connection dropped. The kill switch keeps apps offline until you connect again or disconnect".into()));
        } else {
            // There is no verified proxy hold left.
            self.lift_hold();
            self.set_status(|s| s.error = Some("The connection dropped and couldn't be restored. Connect again".into()));
        }
    }

    // ------------------------------------------------------------------ proxies

    fn selection_key(&self, group: &str) -> String {
        format!("{}/{group}", self.settings().active_profile.unwrap_or_default())
    }

    async fn restore_selections(&self, api: &Mihomo) {
        let prefix = self.selection_key("");
        let wanted: Vec<(String, String)> = self.settings().selections.iter().filter_map(|(k, v)| k.strip_prefix(&prefix).map(|g| (g.to_string(), v.clone()))).collect();
        for (group, name) in wanted {
            let _ = api.select(&group, &name).await;
        }
    }

    /// Groups and nodes, live from the core if it is running, otherwise from the profile.
    pub async fn proxies(&self) -> Result<ProxySnapshot> {
        let (api, xray_nodes) = {
            let run = self.run.lock().await;
            match run.as_ref() {
                Some(r) => (r.api.clone(), (r.front_kind == CoreKind::Xray).then(|| r.nodes.clone())),
                None => (None, None),
            }
        };
        if let Some(api) = api {
            let mut snap = api.proxies().await?;
            let cached = self.delays.read().unwrap().clone();
            for (name, p) in snap.proxies.iter_mut() {
                if p.delay.is_none() {
                    p.delay = cached.get(name).copied().flatten();
                }
            }
            return Ok(snap);
        }
        let nodes = match xray_nodes {
            Some(n) => n,
            None => match self.active() {
                Ok((p, body, n)) if p.format == Format::Clash && p.core != CorePreference::Xray => {
                    return Ok(self.offline_clash_snapshot(&body, &n));
                }
                Ok((_, _, n)) => n,
                Err(_) => return Ok(ProxySnapshot::default()),
            },
        };
        Ok(self.offline_snapshot(&nodes))
    }

    /// A disconnected Clash profile: its own groups, with remembered selections.
    fn offline_clash_snapshot(&self, body: &str, nodes: &[Node]) -> ProxySnapshot {
        let delays = self.delays.read().unwrap().clone();
        let selections = self.settings().selections;
        let mut proxies: HashMap<String, ProxyInfo> = nodes
            .iter()
            .map(|n| {
                let d = delays.get(&n.name).copied().flatten();
                (n.name.clone(), ProxyInfo { name: n.name.clone(), kind: n.protocol_label(), udp: n.udp, alive: d.is_some(), delay: d })
            })
            .collect();
        let groups: Vec<ProxyGroup> = kova_core::clash::groups(body)
            .into_iter()
            .map(|g| {
                let saved = selections.get(&self.selection_key(&g.name)).filter(|s| g.members.contains(s)).cloned();
                let now = saved.or_else(|| g.members.first().cloned()).unwrap_or_default();
                proxies.insert(g.name.clone(), ProxyInfo { name: g.name.clone(), kind: g.kind.clone(), udp: true, alive: true, delay: None });
                ProxyGroup { name: g.name, kind: g.kind, now, all: g.members }
            })
            .collect();
        ProxySnapshot { groups, proxies }
    }

    fn offline_snapshot(&self, nodes: &[Node]) -> ProxySnapshot {
        let delays = self.delays.read().unwrap().clone();
        let names: Vec<String> = nodes.iter().map(|n| n.name.clone()).collect();
        let mut proxies: HashMap<String, ProxyInfo> = nodes
            .iter()
            .map(|n| {
                let d = delays.get(&n.name).copied().flatten();
                (n.name.clone(), ProxyInfo { name: n.name.clone(), kind: n.protocol_label(), udp: n.udp, alive: d.is_some(), delay: d })
            })
            .collect();
        let fastest = names.iter().filter_map(|n| delays.get(n).copied().flatten().map(|d| (n.clone(), d))).min_by_key(|(_, d)| *d).map(|(n, _)| n).or_else(|| names.first().cloned()).unwrap_or_default();
        let mut all = vec![AUTO.to_string(), FALLBACK.to_string()];
        all.extend(names.iter().cloned());
        let settings = self.settings();
        let chosen = saved_server(&settings, settings.active_profile.as_deref().unwrap_or_default())
            .filter(|name| all.contains(name)).unwrap_or_else(|| AUTO.to_string());
        for (g, kind) in [(AUTO, "URLTest"), (FALLBACK, "Fallback")] {
            proxies.insert(g.into(), ProxyInfo { name: g.into(), kind: kind.into(), udp: true, alive: true, delay: delays.get(&fastest).copied().flatten() });
        }
        ProxySnapshot {
            groups: vec![
                ProxyGroup { name: PROXY.into(), kind: "Selector".into(), now: chosen, all },
                ProxyGroup { name: AUTO.into(), kind: "URLTest".into(), now: fastest.clone(), all: names.clone() },
                ProxyGroup { name: FALLBACK.into(), kind: "Fallback".into(), now: fastest, all: names },
            ],
            proxies,
        }
    }

    pub async fn select(&self, group: &str, name: &str) -> Result<()> {
        let choice = self.changing_selection().await;
        let key = self.selection_key(group);
        self.change_settings(|s| {
            s.selections.insert(key, name.to_string());
            Ok(())
        })?;
        let (api, front) = {
            let run = self.run.lock().await;
            (run.as_ref().and_then(|r| r.api.clone()), run.as_ref().map(|r| r.front_kind))
        };
        if front == Some(CoreKind::Xray) || (front.is_none() && group == PROXY) {
            self.change_settings(|s| {
                s.xray_selection = (name != AUTO && name != FALLBACK).then(|| name.to_string());
                Ok(())
            })?;
        }
        match (api, front) {
            (Some(api), _) => {
                api.select(group, name).await?;
                drop(choice);
                // Existing connections keep their old route; close those through this group
                // so the switch is immediate. The others (a Direct rule's) are not affected.
                let _ = api.close_via(group).await;
                Ok(())
            }
            (None, Some(CoreKind::Xray)) => {
                drop(choice);
                self.restart().await
            }
            _ => Ok(()),
        }
    }

    /// Measure latency for `names` (or every node). Uses the running Mihomo, or a
    /// temporary one on spare ports when disconnected or running Xray.
    pub async fn test_delays(&self, names: Option<Vec<String>>) -> Result<HashMap<String, Option<u32>>> {
        let running_api = self.run.lock().await.as_ref().and_then(|r| r.api.clone());
        let (api, tester) = match running_api {
            Some(a) => (a, None),
            None => {
                let (r, _) = self.launch(Purpose::Tester, self.settings().core).await?;
                (r.api.clone().expect("tester runs mihomo"), Some(r))
            }
        };
        let full_test = names.is_none();
        let names = match names {
            Some(n) => n,
            None => {
                let snap = api.proxies().await?;
                let groups: Vec<&str> = snap.groups.iter().map(|g| g.name.as_str()).collect();
                // Built-in policies (DIRECT, REJECT, PASS-RULE, ...) have no server to test.
                let builtin_kinds = ["Direct", "Reject", "RejectDrop", "Pass", "Compatible", "Dns"];
                let builtin_names = ["DIRECT", "REJECT", "REJECT-DROP", "PASS", "PASS-RULE", "COMPATIBLE"];
                snap.proxies
                    .values()
                    .filter(|p| !groups.contains(&p.name.as_str()) && !builtin_kinds.contains(&p.kind.as_str()) && !builtin_names.contains(&p.name.as_str()))
                    .map(|p| p.name.clone())
                    .collect()
            }
        };
        let test_url = self.settings().core.test_url().to_string();
        // A test started later (pressing "Test latency" during the one after connecting)
        // takes over: this one stops starting new checks.
        let run = self.delay_run.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        let current = || self.delay_run.load(std::sync::atomic::Ordering::SeqCst) == run;
        // Dead servers each wait out the timeout, so many go at once.
        let at_once = if cfg!(target_os = "android") { 32 } else { 64 };
        let mut checks = futures_util::stream::iter(names)
            .take_while(|_| std::future::ready(current()))
            .map(|n| {
                let api = api.clone();
                let test_url = &test_url;
                async move {
                    let d = api.delay(&n, test_url, 5000).await.ok().flatten();
                    (n, d)
                }
            })
            .buffer_unordered(at_once);
        // Results go out as they come, a few times a second, so fast servers show at once.
        let mut map: HashMap<String, Option<u32>> = HashMap::new();
        let mut batch: HashMap<String, Option<u32>> = HashMap::new();
        let mut sent = std::time::Instant::now();
        while let Some((n, d)) = checks.next().await {
            map.insert(n.clone(), d);
            batch.insert(n, d);
            if sent.elapsed() >= Duration::from_millis(250) {
                self.delays.write().unwrap().extend(batch.clone());
                self.emit(Event::Delays { delays: std::mem::take(&mut batch) });
                sent = std::time::Instant::now();
            }
        }
        drop(checks);
        // Nothing answered: say why in the log, as the toast can only say that.
        if current()
            && !map.is_empty()
            && map.values().all(Option::is_none)
            && let Some(first) = map.keys().next()
        {
            let why = api.delay_failure(first, &test_url, 5000).await;
            self.emit(Event::Log { source: "kova".into(), level: "warning".into(), message: format!("none of {} servers answered {test_url} within 5 s; {first}: {why}", map.len()) });
        }
        let on_main_core = tester.is_none();
        if let Some(t) = tester {
            t.shutdown().await;
        }
        if !batch.is_empty() {
            self.delays.write().unwrap().extend(batch.clone());
            self.emit(Event::Delays { delays: batch });
        }
        // A Fastest-server group keeps its pick until its own interval runs out, however
        // fresh the per-server numbers are: ask Kova's own groups (Auto and the per-country
        // ones) to check their members now, so they move to the best one at once. Only
        // after a full test, on the connection in use (not the short-lived tester), and
        // only if no newer test took over. Imported profiles' own groups are left alone:
        // they use their own test address. It runs detached, after the results above went
        // out, so neither the command's return nor the "testing" state waits for it
        // (each group check can take up to 5 s), and two groups at a time keep it from
        // probing every member of every group at once.
        if full_test && on_main_core && current() && let Ok(snap) = api.proxies().await {
            let groups: Vec<String> = snap
                .groups
                .iter()
                .filter(|g| g.kind == "URLTest" && (g.name == AUTO || g.name.ends_with(" · fastest")))
                .map(|g| g.name.clone())
                .collect();
            if !groups.is_empty() {
                tokio::spawn(async move {
                    futures_util::stream::iter(groups)
                        .map(|g| {
                            let api = api.clone();
                            let test_url = test_url.clone();
                            async move {
                                let _ = api.group_delay(&g, &test_url, 5000).await;
                            }
                        })
                        .buffer_unordered(2)
                        .for_each(|_| std::future::ready(()))
                        .await;
                });
            }
        }
        Ok(map)
    }

    /// Latency spread, jitter and loss of the connection now: ten probes to the latency
    /// test address, through the proxy while connected and directly otherwise.
    pub async fn check_quality(&self) -> Result<crate::quality::Quality> {
        let url = self.settings().core.test_url().to_string();
        crate::quality::probe(&url, self.proxy_url().as_deref(), 10, Duration::from_secs(5)).await
    }

    /// Android: the screen went off or on.
    pub fn set_quiet(&self, quiet: bool) {
        self.quiet.store(quiet, std::sync::atomic::Ordering::Relaxed);
    }

    /// Android: the phone had no network at all (airplane mode, a tunnel) and has one again.
    /// The core's connections, and the sockets it keeps for its servers, died with the old
    /// one, and the network usually comes back as the same kind, so nothing else notices.
    /// Starting the core over is what reconnecting by hand does.
    pub async fn network_restored(&self) {
        use std::sync::atomic::Ordering::SeqCst;
        // The link and its DNS are not ready the moment the network reports back.
        tokio::time::sleep(Duration::from_millis(1500)).await;
        if !self.status().running || !self.has_tun_fd() || self.network_restarting.swap(true, SeqCst) {
            return;
        }
        let restarted = self.restart().await;
        self.network_restarting.store(false, SeqCst);
        match restarted {
            Ok(()) => self.emit(Event::Log { source: "kova".into(), level: "info".into(), message: "the network came back; the connection was started over".into() }),
            Err(e) => tracing::warn!("restart after the network came back failed: {e}"),
        }
    }

    /// Android: the phone moved between Wi-Fi and mobile data. With a server set for
    /// Android: the DNS servers of the network the phone is on. Sites that go direct are
    /// looked up with them too, as some Wi-Fi networks let no other DNS server answer. A
    /// change while connected restarts the core: the new network has broken its
    /// connections anyway.
    pub async fn set_network_dns(&self, dns: Vec<String>) {
        let dns: Vec<String> = dns.iter().map(|d| d.trim()).filter(|d| d.parse::<std::net::IpAddr>().is_ok()).map(String::from).collect();
        if dns.is_empty() {
            return;
        }
        {
            let mut cur = self.network_dns.write().unwrap();
            if *cur == dns {
                return;
            }
            *cur = dns;
        }
        if self.status().running && self.has_tun_fd()
            && let Err(e) = self.restart().await
        {
            tracing::warn!("restart for the new network's DNS failed: {e}");
        }
    }

    /// mobile data, switch to it there and back to the usual choice on Wi-Fi. Neither
    /// switch is saved as the user's choice, which stays the Wi-Fi one.
    pub async fn network_changed(&self, mobile: bool) {
        use std::sync::atomic::Ordering::Relaxed;
        if self.on_mobile.swap(mobile, Relaxed) == mobile || self.settings().mobile_server.is_none() {
            return;
        }
        self.apply_network_choice(true).await;
    }

    // A native Clash selector need not contain Kova's Auto. Remember the
    // core's actual choice, including the default of a provider-backed group.
    async fn remember_wifi_choice(&self, id: u64, api: &Mihomo, main: &str) {
        if self.wifi_choice.lock().unwrap().as_ref().is_some_and(|(run, group, _)| *run == id && group == main) {
            return;
        }
        if let Ok(snap) = api.proxies().await
            && let Some(group) = snap.groups.into_iter().find(|g| g.name == main && !g.now.is_empty())
        {
            *self.wifi_choice.lock().unwrap() = Some((id, group.name, group.now));
        }
    }

    /// Select the main group's server for the current network: the mobile-data one on
    /// mobile data (when set), else the user's own choice. `network_changed`: the phone
    /// moved to another network, so every open connection has a dead path.
    async fn apply_network_choice(&self, network_changed: bool) {
        let choice = self.changing_selection().await;
        let mobile = self.on_mobile.load(std::sync::atomic::Ordering::Relaxed);
        let (id, api, main) = {
            let run = self.run.lock().await;
            match run.as_ref() {
                Some(r) => (r.id, r.api.clone(), r.main_group.clone()),
                None => return,
            }
        };
        let Some(api) = api else { return };
        let (target, on_mobile_server) = match self.settings().mobile_server.filter(|_| mobile) {
            Some(server) => {
                self.remember_wifi_choice(id, &api, &main).await;
                (server, true)
            }
            None => {
                let saved = self.settings().selections.get(&self.selection_key(&main)).cloned();
                let previous = self.wifi_choice.lock().unwrap().take()
                    .filter(|(run, group, _)| *run == id && *group == main).map(|(_, _, name)| name);
                // A provider refresh can leave a saved choice that Mihomo rejected
                // at startup. Prefer a live member over that obsolete name.
                let group = api.proxies().await.ok().and_then(|snap| snap.groups.into_iter().find(|g| g.name == main));
                let Some(target) = (match group {
                    Some(group) => saved.into_iter().chain(previous).find(|name| group.all.contains(name))
                        .or_else(|| group.all.into_iter().next()),
                    None => previous.or(saved),
                }) else { return };
                (target, false)
            }
        };
        if api.select(&main, &target).await.is_ok() {
            drop(choice);
            if network_changed {
                // Connections made on the other network have a dead path, direct ones too;
                // start them all over.
                let _ = api.close_all().await;
            } else {
                // Only the server for mobile data changed: connections through the main
                // group move to it, the others are not affected.
                let _ = api.close_via(&main).await;
            }
            let text = match (mobile, on_mobile_server) {
                (true, true) => format!("Mobile data: switched to {target}"),
                // The mobile-data server was just turned off in Settings.
                (true, false) => format!("Mobile data: using {target}"),
                (false, _) => format!("Wi-Fi: back to {target}"),
            };
            self.emit(Event::Notice { text });
        }
    }

    /// The main group while connected: its name, its current choice and its members,
    /// for picking a server outside the window (the tray).
    pub async fn main_choices(&self) -> Option<(String, String, Vec<String>)> {
        let (api, main) = {
            let run = self.run.lock().await;
            let r = run.as_ref()?;
            (r.api.clone()?, r.main_group.clone())
        };
        let snap = api.proxies().await.ok()?;
        let g = snap.groups.into_iter().find(|g| g.name == main)?;
        Some((g.name, g.now, g.all))
    }

    /// The node traffic goes through now: the main group's choice, followed through
    /// groups that choose themselves (Auto, Fallback).
    pub async fn current_node(&self) -> Option<String> {
        let (api, main) = {
            let run = self.run.lock().await;
            let r = run.as_ref()?;
            (r.api.clone()?, r.main_group.clone())
        };
        let snap = api.proxies().await.ok()?;
        let mut name = main;
        for _ in 0..6 {
            match snap.groups.iter().find(|g| g.name == name) {
                Some(g) if !g.now.is_empty() => name = g.now.clone(),
                _ => return Some(name),
            }
        }
        Some(name)
    }

    /// Check one site through Kova (when connected) and directly. A site that opens only
    /// directly becomes a smart-routing suggestion to send it direct.
    pub async fn check_site(&self, url: &str) -> crate::sitecheck::SiteResult {
        use crate::sitecheck::Outcome;
        let r = crate::sitecheck::check(url, self.proxy_url().as_deref()).await;
        let works = |o: &Outcome| matches!(o, Outcome::Ok | Outcome::HttpError);
        if let Some(via) = &r.via_kova {
            let host = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string));
            if let (false, true, Some(domain)) = (works(&via.outcome), works(&r.direct.outcome), host.as_deref().and_then(kova_core::smart::rule_target)) {
                let reason = serde_json::to_value(&via.outcome).ok().and_then(|v| v.as_str().map(String::from)).unwrap_or_default();
                let s = kova_core::smart::Suggestion { domain, route: kova_core::smart::Route::Direct, reason, rule: String::new(), origin: kova_core::smart::Origin::SiteCheck, at: crate::store::now() };
                self.smart.suggest(s.clone());
                self.emit(Event::Suggested { domain: s.domain, route: s.route, rule: s.rule, origin: s.origin });
            }
        }
        r
    }

    // ------------------------------------------------------------------ connections

    /// The running Mihomo's controller, if Mihomo runs.
    pub async fn mihomo(&self) -> Option<Mihomo> {
        self.api().await
    }

    #[cfg(windows)]
    pub(crate) async fn active_fake_ip_tun(&self) -> bool {
        let run = self.run.lock().await;
        let st = self.status();
        // The running config includes any DNS section kept from an imported profile.
        // Skip the diagnostic if there is no tracked config for this run.
        st.running && st.tun_active
            && run.as_ref().and_then(|r| r.live.as_deref())
                .is_some_and(|live| mihomo_fake_ip_enabled(&live.config))
    }

    async fn api(&self) -> Option<Mihomo> {
        self.run.lock().await.as_ref().and_then(|r| r.api.clone())
    }

    pub async fn connections(&self) -> Result<ConnectionsSnapshot> {
        Ok(self.live_connections().await?.snapshot)
    }

    pub async fn live_connections(&self) -> Result<LiveConnectionsSnapshot> {
        let source = self.run.lock().await.as_ref().and_then(|r| r.api.clone().map(|api| (r.id, api)));
        let Some((id, api)) = source else { return Ok(LiveConnectionsSnapshot::default()) };
        let mut live = LiveConnectionsSnapshot { snapshot: api.connections().await?, ..Default::default() };
        // Keep the controller's snapshot if the run changed or is busy. Programs
        // can only use the routing metadata when the sampled run is still current.
        if let Ok(run) = self.run.try_lock()
            && let Some(r) = run.as_ref().filter(|r| r.id == id)
        {
            live.run_id = Some(id);
            live.protected_programs = r.protected_programs.clone();
        }
        Ok(live)
    }

    pub async fn close_connection(&self, id: &str) -> Result<()> {
        if let Some(a) = self.api().await {
            a.close_connection(id).await?;
        }
        Ok(())
    }

    pub async fn close_all_connections(&self) -> Result<()> {
        if let Some(a) = self.api().await {
            a.close_all().await?;
        }
        Ok(())
    }

    // ------------------------------------------------------------------ cores

    pub async fn core_status(&self, check_latest: bool) -> Vec<CoreStatus> {
        let dir = self.paths.cores_dir();
        let (m, x) = tokio::join!(cores::status(&dir, CoreKind::Mihomo, check_latest), cores::status(&dir, CoreKind::Xray, check_latest));
        let mut out = vec![m, x];
        // Shoes only where it is published, and only shown, never fetched on its own.
        if cores::available(CoreKind::Shoes) && !cfg!(target_os = "android") {
            out.push(cores::status(&dir, CoreKind::Shoes, check_latest).await);
        }
        out
    }

    /// Install or update a core to its newest release, as the user asks in Settings.
    /// Restarts the connection if that core is in use.
    pub async fn install_core(&self, core: CoreKind) -> Result<String> {
        let tag = cores::install_latest_via(&self.paths.cores_dir(), core, self.proxy_url().as_deref()).await?;
        self.core_replaced(core).await?;
        Ok(tag)
    }

    /// Install the version of a core that Kova ships, for one that is missing (an
    /// AppImage carries none): the version this Kova was tested with, checked against
    /// its pinned checksum, not whatever is newest that day.
    pub async fn install_shipped_core(&self, core: CoreKind) -> Result<String> {
        let tag = cores::install_pinned_via(&self.paths.cores_dir(), core, self.proxy_url().as_deref()).await?;
        self.core_replaced(core).await?;
        Ok(tag)
    }

    /// Restart the connection if it runs on `core`, whose program was just replaced.
    async fn core_replaced(&self, core: CoreKind) -> Result<()> {
        if core == CoreKind::Mihomo {
            self.end_draining().await;
        }
        let in_use = {
            let run = self.run.lock().await;
            run.as_ref().is_some_and(|r| r.front_kind == core || (core == CoreKind::Xray && r.sidecar.is_some()) || (core == CoreKind::Shoes && r.shoes.is_some()))
        };
        if in_use {
            self.restart().await?;
        }
        Ok(())
    }

    /// Whether the current connection runs Mihomo inside the Kova service.
    pub async fn uses_service(&self) -> bool {
        matches!(self.run.lock().await.as_ref().map(|r| &r.front), Some(Front::Service(_)))
    }

    /// Ports the running Xray front uses for metrics (0 when not applicable).
    pub async fn xray_metrics_port(&self) -> u16 {
        self.run.lock().await.as_ref().map(|r| r.metrics_port).unwrap_or(0)
    }
}

/// Keeps the favorites whose profile still exists (keys are "<profile id>/<server>").
fn live_favorites(favorites: Vec<String>, profile_ids: &[String]) -> Vec<String> {
    favorites
        .into_iter()
        .filter(|k| {
            let id = k.split('/').next().unwrap_or("");
            id == COMBINED || profile_ids.iter().any(|p| p == id)
        })
        .collect()
}

/// Why servers that need Shoes were left out; the sentence stays the same and the real
/// cause follows when the install was tried and failed.
fn shoes_drop_reason(available: bool, failure: Option<&str>) -> String {
    if !available {
        return "needs the Shoes core, which has no build for this system yet".into();
    }
    match failure {
        Some(f) => format!("needs the Shoes core, which could not be installed ({f})"),
        None => "needs the Shoes core, which could not be installed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{Engine, parse_log, live_favorites, shoes_drop_reason};

    #[test]
    fn generated_profiles_need_a_server_after_core_and_helper_selection() {
        use super::{Bridges, CorePreference, Format, RuntimeOptions, compat, mihomo_config, require_usable_server, subscription};

        let opts = RuntimeOptions::default();
        let generate = |nodes: &[super::Node], plan: &super::Plan| {
            mihomo_config(Format::Links, "", nodes, plan, &Bridges::new(), &opts, false)
        };
        let link = "masque://edge.example:443?headers=%7B%22Authorization%22%3A%22Basic%20dTpw%22%7D";
        let nodes = subscription::parse(link).unwrap().nodes;
        assert!(generate(&nodes, &compat::plan(&nodes, CorePreference::Mihomo)).is_err());
        assert!(require_usable_server(&nodes, &compat::plan(&nodes, CorePreference::Xray)).is_ok());

        // Auto keeps the original plan for live reload, including missing helpers.
        let mut plan = compat::plan(&nodes, CorePreference::Auto);
        let missing = plan.bridged.pop().unwrap();
        plan.dropped.push((missing, "needs Xray".into()));
        assert!(generate(&nodes, &plan).unwrap_err().to_string().contains("needs Xray"));

        let mixed = subscription::parse(&format!("{link}\ntrojan://pw@other.example:443#Other")).unwrap().nodes;
        let yaml = generate(&mixed, &plan).unwrap();
        let parsed = subscription::parse(&yaml).unwrap();
        assert_eq!(parsed.nodes.len(), 1);
        assert_eq!(parsed.nodes[0].name, "Other");

        let native = subscription::parse("mierus://u:p@h?profile=M&port=443&protocol=TCP").unwrap().nodes;
        assert!(require_usable_server(&native, &compat::plan(&native, CorePreference::Xray)).is_err());
    }

    #[test]
    fn native_clash_providers_and_explicit_direct_do_not_need_generated_servers() {
        use super::{Bridges, CorePreference, Format, RuntimeOptions, compat, mihomo_config, subscription};

        for body in [
            "proxy-providers:\n  sub: {type: file, path: sub.yaml}\nproxy-groups:\n  - {name: Main, type: select, use: [sub]}\n",
            "proxies:\n  - {name: Local, type: direct}\nrules:\n  - MATCH,DIRECT\n",
        ] {
            let nodes = subscription::parse(body).unwrap().nodes;
            let plan = compat::plan(&nodes, CorePreference::Auto);
            mihomo_config(Format::Clash, body, &nodes, &plan, &Bridges::new(), &RuntimeOptions::default(), false).unwrap();
        }
    }

    #[test]
    fn confirms_fake_ip_from_the_merged_mihomo_config() {
        use super::{RuntimeOptions, gen_mihomo, mihomo_fake_ip_enabled};

        let clash_fake_ip = "dns: {enable: true, enhanced-mode: fake-ip}";
        let clash_redir = "dns: {enable: true, enhanced-mode: redir-host}";
        let clash_disabled = "dns: {enable: false, enhanced-mode: fake-ip}";
        let mut opts = RuntimeOptions::default();
        let confirmed = |clash: &str, opts: &RuntimeOptions| {
            mihomo_fake_ip_enabled(&gen_mihomo::merge_clash(clash, opts).unwrap())
        };

        assert!(confirmed(clash_fake_ip, &opts));
        assert!(!confirmed(clash_redir, &opts));
        assert!(!confirmed(clash_disabled, &opts));
        assert!(confirmed("{}", &opts));

        opts.dns.fake_ip = false;
        assert!(confirmed(clash_fake_ip, &opts));
        opts.dns.override_profile = true;
        assert!(!confirmed(clash_fake_ip, &opts));
        opts.dns.fake_ip = true;
        assert!(confirmed(clash_redir, &opts));

        assert!(!mihomo_fake_ip_enabled("dns: {enhanced-mode: fake-ip}"));
        assert!(!mihomo_fake_ip_enabled("dns: ["));
    }

    #[test]
    fn a_proxy_port_taken_for_udp_alone_is_reported() {
        // A port whose TCP side is free: looking at that alone finds nothing wrong.
        let (holder, port) = loop {
            let u = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
            let port = u.local_addr().unwrap().port();
            if super::port_available("127.0.0.1", port).is_ok() {
                break (u, port);
            }
        };
        let err = super::proxy_udp_available(false, port).unwrap_err().to_string();
        assert_eq!(err, format!("Port {port} is already used by another program. Close it or choose another port in Settings"));
        drop(holder);
        super::proxy_udp_available(false, port).unwrap();
        // With LAN sharing, against another program that shares its port the same way.
        let holder = super::proxy_udp(true, 0).unwrap();
        let port = holder.local_addr().unwrap().port();
        assert!(super::proxy_udp_available(true, port).is_err());
        drop(holder);
        super::proxy_udp_available(true, port).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn the_program_holding_a_port_is_named() {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let pid = super::listener_pid("127.0.0.1".parse().unwrap(), port).expect("this process listens on the port");
        assert_eq!(pid, std::process::id());
        // A wildcard bind conflicts with a listener on any IPv4 address.
        assert_eq!(super::listener_pid("0.0.0.0".parse().unwrap(), port), Some(pid));
        let me = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(super::port_owner("127.0.0.1", port), Some(me));
    }

    #[cfg(windows)]
    #[test]
    fn an_ipv6_listener_is_found() {
        // Skipped quietly where IPv6 is switched off.
        let Ok(l) = std::net::TcpListener::bind("[::]:0") else { return };
        let port = l.local_addr().unwrap().port();
        assert_eq!(super::listener_pid("::".parse().unwrap(), port), Some(std::process::id()));
        let me = std::env::current_exe().unwrap().file_name().unwrap().to_string_lossy().into_owned();
        assert_eq!(super::port_owner("::", port), Some(me));
    }

    #[cfg(windows)]
    #[test]
    fn a_listener_on_another_address_is_not_a_conflict() {
        // Skipped quietly where 127.0.0.2 can't be bound.
        let Ok(l) = std::net::TcpListener::bind("127.0.0.2:0") else { return };
        let port = l.local_addr().unwrap().port();
        assert_eq!(super::listener_pid("127.0.0.1".parse().unwrap(), port), None);
        assert_eq!(super::listener_pid("127.0.0.2".parse().unwrap(), port), Some(std::process::id()));
    }

    #[test]
    fn launch_ports_are_distinct_even_with_many_servers() {
        let mut chosen = std::collections::HashSet::from([7890, 7891]);
        for _ in 0..200 {
            super::launch_port(&mut chosen).unwrap();
        }
        assert_eq!(chosen.len(), 202);
    }

    #[tokio::test]
    async fn returning_to_an_xray_profile_restores_the_server_used_for_launch() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path()).unwrap();
        let a = engine.add_profile("trojan://pw@a.example:443#A", None).await.unwrap();
        let b = engine.add_profile("trojan://pw@b.example:443#B", None).await.unwrap();
        engine.set_active_profile(&a.id).await.unwrap();
        engine.select(super::PROXY, "A").await.unwrap();
        engine.set_active_profile(&b.id).await.unwrap();
        assert!(super::saved_server(&engine.settings(), &b.id).is_none());
        engine.set_active_profile(&a.id).await.unwrap();
        assert_eq!(super::saved_server(&engine.settings(), &a.id).as_deref(), Some("A"));
        assert_eq!(engine.proxies().await.unwrap().groups[0].now, "A");
    }

    #[tokio::test]
    async fn removing_a_profile_drops_its_favorites() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path()).unwrap();
        let a = engine.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        let b = engine.add_profile("trojan://pw@b.example:443#B", Some("two".into())).await.unwrap();
        let mut s = engine.settings();
        s.favorites = vec![format!("{}/A", a.id), format!("{}/B", b.id), format!("{}/A2", a.id)];
        *engine.settings.write().unwrap() = s.clone();
        s.save(&engine.paths).unwrap();
        engine.remove_profile(&a.id).await.unwrap();
        let kept = vec![format!("{}/B", b.id)];
        assert_eq!(engine.settings().favorites, kept);
        // Saved too, not only in memory.
        let reopened = Engine::new(dir.path()).unwrap();
        assert_eq!(reopened.settings().favorites, kept);
    }

    #[tokio::test]
    async fn removing_a_profile_keeps_favorites_of_one_whose_id_starts_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path()).unwrap();
        engine.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        engine.add_profile("trojan://pw@b.example:443#B", Some("two".into())).await.unwrap();
        {
            let mut idx = engine.profiles.write().unwrap();
            idx.profiles[0].id = "p1".into();
            idx.profiles[1].id = "p10".into();
        }
        let mut s = engine.settings();
        s.favorites = vec!["p1/A".into(), "p10/B".into()];
        *engine.settings.write().unwrap() = s;
        engine.remove_profile("p1").await.unwrap();
        assert_eq!(engine.settings().favorites, vec!["p10/B".to_string()]);
    }

    #[tokio::test]
    async fn a_settings_save_ignores_the_favorites_it_carries() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path()).unwrap();
        let a = engine.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        let kept = vec![format!("{}/A", a.id)];
        engine.set_favorites(kept.clone()).await.unwrap();
        // A save prepared before the star was set carries the old (empty) list.
        let mut stale = engine.settings();
        stale.favorites = Vec::new();
        stale.core.mixed_port = 7999;
        engine.update_settings(stale).await.unwrap();
        assert_eq!(engine.settings().core.mixed_port, 7999);
        assert_eq!(engine.settings().favorites, kept);
        // Nor can a save add keys.
        let mut s = engine.settings();
        s.favorites = vec![format!("{}/A", a.id), "gone/B".into(), "x/Y".into()];
        engine.update_settings(s).await.unwrap();
        assert_eq!(engine.settings().favorites, kept);
        assert_eq!(Engine::new(dir.path()).unwrap().settings().favorites, kept);
    }

    #[tokio::test]
    async fn set_favorites_keeps_live_keys_and_saves_only_them() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path()).unwrap();
        let a = engine.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        let before = engine.settings();
        let want = vec![format!("{}/A", a.id), "gone/B".into(), format!("{}/C", super::COMBINED)];
        let stored = engine.set_favorites(want).await.unwrap();
        let kept = vec![format!("{}/A", a.id), format!("{}/C", super::COMBINED)];
        assert_eq!(stored, kept);
        assert_eq!(engine.settings().favorites, kept);
        // Nothing else changed, and the core was not touched.
        let mut expect = before;
        expect.favorites = kept.clone();
        assert_eq!(serde_json::to_value(engine.settings()).unwrap(), serde_json::to_value(expect).unwrap());
        assert!(!engine.status().running);
        // Persisted across reopening, and a smaller list replaces the old one.
        let reopened = Engine::new(dir.path()).unwrap();
        assert_eq!(reopened.settings().favorites, kept);
        assert!(reopened.set_favorites(Vec::new()).await.unwrap().is_empty());
        assert!(Engine::new(dir.path()).unwrap().settings().favorites.is_empty());
    }

    #[test]
    fn the_shoes_drop_reason_names_the_cause() {
        assert_eq!(shoes_drop_reason(true, None), "needs the Shoes core, which could not be installed");
        let r = shoes_drop_reason(true, Some("the download took too long"));
        assert!(r.starts_with("needs the Shoes core, which could not be installed") && r.contains("took too long"), "{r}");
        assert!(shoes_drop_reason(false, Some("x")).contains("no build for this system"));
    }

    #[test]
    fn live_favorites_match_the_whole_profile_id() {
        let ids = vec!["p10".to_string()];
        let kept = live_favorites(vec!["p1/A".into(), "p10/B".into(), "combined/C".into()], &ids);
        assert_eq!(kept, vec!["p10/B".to_string(), "combined/C".to_string()]);
    }

    #[test]
    fn tun_failure_from_log_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path()).unwrap();
        let sink = engine.log_sink(false);
        sink("mihomo", r#"time="2026-10-20T11:59:13+03:00" level=error msg="Start TUN listening error: configure tun interface: set ipv4 address: The object already exists.""#);
        let err = engine.tun_error.read().unwrap().clone().expect("TUN failure recorded");
        assert!(err.contains("The object already exists"), "{err}");
        // Other cores' lines and ordinary lines are ignored.
        let other = Engine::new(tempfile::tempdir().unwrap().path()).unwrap();
        other.log_sink(false)("xray", "2026/10/20 12:00:00 [Error] TUN listening error: x");
        other.log_sink(false)("mihomo", r#"time="x" level=info msg="[TCP] a.example:443""#);
        assert!(other.tun_error.read().unwrap().is_none());
    }

    #[test]
    fn log_lines() {
        let (l, m) = parse_log("mihomo", r#"time="2026-10-20T12:00:00.1+03:00" level=warning msg="[TCP] dial Proxy (match Match/) to a.example:443 error: timeout""#);
        assert_eq!(l, "warning");
        assert!(m.starts_with("[TCP] dial Proxy"));
        let (l, m) = parse_log("xray", "2026/10/20 12:00:00.123456 [Info] infra/conf/serial: Reading config");
        assert_eq!(l, "info");
        assert_eq!(m, "infra/conf/serial: Reading config");
        let (l, m) = parse_log("xray", "2026/10/20 12:00:00.123456 from 127.0.0.1:5000 accepted tcp:a.example:443 [http-in -> X]");
        assert_eq!(l, "info");
        assert!(m.starts_with("from 127.0.0.1"));
    }

    #[test]
    fn providers_on_this_computer_are_refused() {
        use super::provider_host;
        for url in [
            "http://localhost/sub",
            "http://LOCALHOST./sub",
            "http://app.localhost:8080/sub",
            "http://127.0.0.1/sub",
            "http://127.9.8.7:81/sub",
            "http://[::1]/sub",
            "http://[::ffff:127.0.0.1]/sub",
            "http://169.254.169.254/latest/meta-data",
            "http://[fe80::1]/sub",
            "http://0.0.0.0/sub",
            "http://[::]/sub",
            "not a url",
        ] {
            assert_eq!(provider_host(url), None, "{url}");
        }
        // LAN addresses and names are allowed (a server at home), and the host is lower case.
        assert_eq!(provider_host("http://192.168.1.5:8080/sub").as_deref(), Some("192.168.1.5"));
        assert_eq!(provider_host("https://10.0.0.2/sub").as_deref(), Some("10.0.0.2"));
        assert_eq!(provider_host("https://Sub.Example.com/x?y=1").as_deref(), Some("sub.example.com"));
        assert_eq!(super::url_host("https://Sub.Example.com:8443/x").as_deref(), Some("sub.example.com"));
    }

    #[test]
    fn a_provider_on_this_computer_needs_a_subscription_there_too() {
        use super::provider_allowed;
        // A subscription on a public host: a provider on this computer is refused.
        assert!(!provider_allowed("http://127.0.0.1:9/p", Some("https://sub.example.com/s")));
        assert!(provider_allowed("https://sub.example.com/p", Some("https://sub.example.com/s")));
        assert!(provider_allowed("https://other.example.org/p", Some("https://sub.example.com/s")));
        // A converter running here: its own host is fine, another local address is not.
        assert!(provider_allowed("http://127.0.0.1:25500/p", Some("http://127.0.0.1:25500/sub?x=1")));
        assert!(!provider_allowed("http://localhost:25500/p", Some("http://127.0.0.1:25500/sub")));
        // A local profile is the user's own config: nothing is refused.
        assert!(provider_allowed("http://127.0.0.1:25500/p", None));
    }

    #[tokio::test]
    async fn only_a_local_profile_is_the_users_own() {
        let dir = tempfile::tempdir().unwrap();
        let e = super::Engine::new(dir.path()).unwrap();
        // The combined list says it is local, but its servers are other profiles'.
        let combined = e.combined_profile(0);
        assert!(!super::is_own(&combined));
        let local = super::Profile { id: "mine".into(), ..combined };
        assert!(super::is_own(&local));
        let source = crate::store::Source::Remote { url: "https://sub.example.com/s".into(), backup_urls: Vec::new(), user_agent: None, update_hours: 12, via_proxy: true, headers: Vec::new() };
        assert!(!super::is_own(&super::Profile { source, ..local }));
    }

    /// A refused provider's file is a list Kova reads as having a server.
    #[test]
    fn a_refused_providers_file_has_a_server() {
        assert!(kova_core::gen_mihomo::provider_has_servers(super::REFUSED_PROVIDER));
    }

    #[tokio::test]
    async fn a_refused_provider_is_replaced_by_a_server_that_cannot_connect() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let home = dir.path().join("home");
        let body = "proxy-providers:
  Mine: {type: http, url: 'http://127.0.0.1:9/sub', interval: 3600}
proxy-groups:
  - {name: Sel, type: select, use: [Mine]}
rules:
  - MATCH,Sel
";
        let (out, files) = e.localize_providers(body, &home, super::ProviderRoute::Connect { via_proxy: false }, Some("https://sub.example.com/s")).await;
        assert!(!out.contains("127.0.0.1") && !out.contains("http"), "{out}");
        assert!(out.contains("type: \"file\"") && out.contains("use:"), "{out}");
        let file = super::gen_mihomo::provider_file("Mine");
        assert_eq!(files, [(file.clone(), super::REFUSED_PROVIDER.to_string())]);
        assert_eq!(std::fs::read_to_string(home.join(file)).unwrap(), super::REFUSED_PROVIDER);
    }

    /// Mihomo fetches rule lists itself: one aimed at this computer by a subscription from
    /// elsewhere never reaches it. A local profile, and a subscription on that host, may.
    #[tokio::test]
    async fn a_rule_list_on_this_computer_is_not_left_for_mihomo_to_fetch() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let home = dir.path().join("home");
        let body = "rule-providers:
  Near: {type: http, behavior: domain, url: 'http://LOCALHOST:9/r', header: {X: [y]}}
  Far: {type: http, behavior: domain, url: 'https://e.example/r'}
rules:
  - RULE-SET,Near,REJECT
";
        let route = || super::ProviderRoute::Connect { via_proxy: false };
        let (out, files) = e.localize_providers(body, &home, route(), Some("https://sub.example.com/s")).await;
        assert!(files.is_empty() && !out.to_ascii_lowercase().contains("localhost") && !out.contains("header"), "{out}");
        assert!(out.contains("kova.invalid") && out.contains("https://e.example/r"), "{out}");
        for own in [None, Some("http://localhost:25500/sub")] {
            let (out, _) = e.localize_providers(body, &home, route(), own).await;
            assert_eq!(out, body, "{own:?}");
        }
    }

    #[test]
    fn routing_data_is_due_by_age_without_a_marker_and_not_again_after_a_failure() {
        use super::{geodata_age, geodata_due_at};
        use kova_core::options::GeoSource;
        let day = 86_400;
        let now = 1_000 * day;
        let marker = |source: &GeoSource, age_days: i64| crate::geodata::Marker { source: source.id().to_string(), verified: true, updated_at: now - age_days * day };
        let d = GeoSource::Default;
        // The files that came with Xray, no marker: due by age, not before.
        assert!(!geodata_due_at(&d, None, Some(2 * day), now, 0));
        assert!(geodata_due_at(&d, None, Some(30 * day), now, 0));
        // Missing files are due, and another source than the default is wanted at once.
        assert!(geodata_due_at(&d, None, None, now, 0));
        assert!(geodata_due_at(&GeoSource::Runetfreedom, None, Some(day / 24), now, 0));
        // With a marker: by its age, its source, and the files being there.
        assert!(!geodata_due_at(&d, Some(&marker(&d, 1)), Some(day), now, 0));
        assert!(geodata_due_at(&d, Some(&marker(&d, 30)), Some(day), now, 0));
        assert!(geodata_due_at(&d, Some(&marker(&GeoSource::Runetfreedom, 0)), Some(0), now, 0));
        assert!(geodata_due_at(&d, Some(&marker(&d, 1)), None, now, 0));
        // After a failure, an hour's pause.
        assert!(!geodata_due_at(&d, None, None, now, now - 600));
        assert!(geodata_due_at(&d, None, None, now, now - 3_700));

        // The age is the older file's; a missing file is None.
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(geodata_age(dir.path(), now), None);
        let t = |days: u64| std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(now as u64 - days * 86_400);
        for (f, days) in [("geoip.dat", 3), ("geosite.dat", 10)] {
            let file = std::fs::File::create(dir.path().join(f)).unwrap();
            file.set_modified(t(days)).unwrap();
        }
        assert_eq!(geodata_age(dir.path(), now), Some(10 * day));
    }

    #[tokio::test]
    async fn a_subscriptions_rule_provider_on_this_computer_keeps_no_address() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let home = dir.path().join("home");
        let body = "rule-providers:
  Local: {type: http, behavior: domain, url: 'http://127.0.0.1:9/r', header: {X: [secret]}, proxy: Sel}
rules:
  - RULE-SET,Local,DIRECT
";
        let (out, files) = e.localize_providers(body, &home, super::ProviderRoute::Connect { via_proxy: false }, Some("https://sub.example.com/s")).await;
        assert!(!out.contains("127.0.0.1") && !out.contains("secret") && !out.contains("url") && !out.contains("proxy:"), "{out}");
        assert!(out.contains("type: \"inline\"") && files.is_empty(), "{out}");
        // A converter on this computer, and the user's own file, keep theirs.
        for sub in [Some("http://127.0.0.1:25500/sub"), None] {
            assert_eq!(e.localize_providers(body, &home, super::ProviderRoute::Connect { via_proxy: false }, sub).await.0, body);
        }
    }

    #[tokio::test]
    async fn only_a_provider_on_the_subscription_origin_gets_the_device_id() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = listener.local_addr().unwrap();
        let body = format!("proxy-providers:\n  Mine: {{type: http, url: 'http://{host}/p', interval: 3600}}\n");
        for (sub, expected) in [
            (format!("http://{host}/sub"), true),
            (format!("https://{host}/sub"), false),
            (format!("http://127.0.0.1:{}/sub", host.port() ^ 1), false),
        ] {
            let serve = async {
                let (mut stream, _) = tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
                let mut lines = BufReader::new(&mut stream).lines();
                let mut sent = false;
                while let Some(line) = lines.next_line().await.unwrap() {
                    if line.is_empty() { break; }
                    sent |= line.to_ascii_lowercase().starts_with("x-hwid:");
                }
                stream.write_all(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await.unwrap();
                sent
            };
            let (sent, _) = tokio::join!(serve, e.localize_providers(&body, dir.path(), super::ProviderRoute::Compare, Some(&sub)));
            assert_eq!(sent, expected, "{sub}");
        }
    }

    /// A provider that redirects to this computer fails closed like one that starts there:
    /// Mihomo must not be left to fetch the address itself.
    #[tokio::test]
    async fn a_provider_redirected_to_this_computer_fails_closed() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let host = l.local_addr().unwrap();
        tokio::spawn(async move {
            let (mut s, _) = l.accept().await.unwrap();
            let mut buf = vec![0; 4096];
            let _ = s.read(&mut buf).await;
            let _ = s.write_all(b"HTTP/1.1 302 Found\r\nlocation: http://localhost:1/x\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").await;
        });
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let home = dir.path().join("home");
        let body = format!("proxy-providers:\n  Mine: {{type: http, url: 'http://{host}/p', interval: 3600}}\nproxy-groups:\n  - {{name: Sel, type: select, use: [Mine]}}\nrules:\n  - MATCH,Sel\n");
        // The subscription is on that same host (a converter here): the provider itself is allowed.
        let (out, files) = e.localize_providers(&body, &home, super::ProviderRoute::Connect { via_proxy: false }, Some(&format!("http://{host}/sub"))).await;
        assert!(out.contains("type: \"file\"") && !out.contains("http://"), "{out}");
        assert_eq!(files, [(super::gen_mihomo::provider_file("Mine"), super::REFUSED_PROVIDER.to_string())]);
    }

    #[test]
    fn a_backup_leaves_out_the_installs_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let s = e.settings();
        assert!(!s.core.secret.is_empty() && !s.core.local_password.is_empty() && !s.device_id.is_empty());
        let text = e.export_backup(None).unwrap();
        for v in [&s.core.secret, &s.core.local_password, &s.device_id] {
            assert!(!text.contains(v.as_str()));
        }
        let b = crate::backup::read(&text, None).unwrap();
        assert!(b.settings.core.secret.is_empty() && b.settings.core.local_password.is_empty() && b.settings.device_id.is_empty());
    }

    /// Backups made before the secrets were left out carry them; both kinds import, and
    /// this install keeps its own.
    #[tokio::test]
    async fn importing_a_backup_keeps_the_installs_secrets() {
        for with_secrets in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let e = Engine::new(dir.path()).unwrap();
            let before = e.settings();
            let mut settings = crate::store::Settings { system_proxy: false, ..Default::default() };
            if with_secrets {
                settings.core.secret = "old-secret".into();
                settings.core.local_password = "old-password".into();
                settings.device_id = "old-device".into();
            }
            let b = crate::backup::Backup { kova: "0.0.0".into(), created: 1, settings, profiles: vec![] };
            let text = crate::backup::write(&b, None).unwrap();
            e.import_backup(crate::backup::read(&text, None).unwrap(), true).await.unwrap();
            let after = e.settings();
            assert_eq!(after.core.secret, before.core.secret);
            assert_eq!(after.core.local_password, before.core.local_password);
            assert_eq!(after.device_id, before.device_id);
        }
    }

    /// Kova once saved ranges such as `/032`, which can no longer be typed: a backup
    /// that holds them still restores, with the length written plainly.
    #[tokio::test]
    async fn a_backup_with_an_older_address_range_restores() {
        use kova_core::options::{Rule, RuleKind};
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let rule = |value: &str| Rule::new(RuleKind::IpCidr, value, "DIRECT");
        let mut settings = crate::store::Settings { system_proxy: false, ..Default::default() };
        settings.core.custom_rules = vec![rule("10.0.0.0/08"), rule("2001:db8::/+32")];
        let b = crate::backup::Backup { kova: "0.0.0".into(), created: 1, settings, profiles: vec![] };
        e.import_backup(b, true).await.unwrap();
        assert_eq!(e.settings().core.custom_rules, [rule("10.0.0.0/8"), rule("2001:db8::/32")]);

        // Typed now, it is still refused.
        let mut s = e.settings();
        s.core.custom_rules.push(rule("192.168.0.0/016"));
        assert!(e.update_settings(s).await.unwrap_err().to_string().contains("can't be used"));
    }

    /// Rules switched off survive the settings file, a restart and a backup, and a settings
    /// file written before the switch existed loads with every rule on.
    #[tokio::test]
    async fn a_rule_switched_off_stays_off_in_settings_and_backups() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            r#"{"system_proxy": false, "core": {"custom_rules": [{"kind": "domain", "value": "a.example", "target": "DIRECT"}, {"kind": "process-name", "value": "b.exe", "target": "REJECT"}]}}"#,
        )
        .unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let old = e.settings().core.custom_rules;
        assert_eq!(old.len(), 2);
        assert!(old.iter().all(|r| !r.disabled), "{old:?}");

        let mut s = e.settings();
        s.core.custom_rules[1].disabled = true;
        e.update_settings(s).await.unwrap();
        let file = std::fs::read_to_string(dir.path().join("settings.json")).unwrap();
        assert_eq!(file.matches("\"disabled\": true").count() + file.matches("\"disabled\":true").count(), 1, "{file}");
        let again = Engine::new(dir.path()).unwrap();
        let flags: Vec<bool> = again.settings().core.custom_rules.iter().map(|r| r.disabled).collect();
        assert_eq!(flags, [false, true], "the same folder again, as after a restart of Kova");

        let text = again.export_backup(None).unwrap();
        let other = tempfile::tempdir().unwrap();
        let to = Engine::new(other.path()).unwrap();
        to.import_backup(crate::backup::read(&text, None).unwrap(), true).await.unwrap();
        assert_eq!(to.settings().core.custom_rules, again.settings().core.custom_rules);
        assert!(to.settings().core.custom_rules[1].disabled);
        // A backup from an older Kova has no such field.
        let older = text.replace("\"disabled\": true", "\"x\": 1").replace("\"disabled\":true", "\"x\":1");
        let third = tempfile::tempdir().unwrap();
        let from_old = Engine::new(third.path()).unwrap();
        from_old.import_backup(crate::backup::read(&older, None).unwrap(), true).await.unwrap();
        assert!(older != text && from_old.settings().core.custom_rules.iter().all(|r| !r.disabled));
    }

    #[test]
    fn losing_the_system_proxy_publishes_a_status_with_the_core_still_running() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        e.set_status(|s| s.running = true);
        let mut events = e.subscribe();
        assert!(!e.set_system_proxy_active(true));
        assert!(matches!(events.try_recv().unwrap(), super::Event::Status(s) if s.system_proxy_active));
        assert!(e.observe_system_proxy(7890));
        assert!(matches!(events.try_recv().unwrap(), super::Event::Status(s) if s.running && !s.tun_active && !s.system_proxy_active));
        assert!(!e.observe_system_proxy(7890));
        assert!(matches!(events.try_recv(), Err(tokio::sync::broadcast::error::TryRecvError::Empty)));
    }

    #[tokio::test]
    async fn forced_exit_leaves_the_proxy_claim_when_the_run_lock_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let config = e.paths.runtime_dir().join("main").join("config.yaml");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "secret").unwrap();
        let compared = e.paths.runtime_dir().join(".update.1.0.tmp");
        std::fs::create_dir_all(compared.join("providers")).unwrap();
        e.holding.store(true, std::sync::atomic::Ordering::Relaxed);
        e.held_tun.store(true, std::sync::atomic::Ordering::SeqCst);
        let marker = e.paths.proxy_marker();
        // An invalid marker also keeps the test away from the native proxy backend.
        std::fs::write(&marker, b"pending proxy change").unwrap();
        let run = e.run.lock().await;
        let _draining = e.draining.lock().unwrap();
        let _status = e.status.write().unwrap();
        let _settings = e.settings.write().unwrap();
        let epoch = e.stop_epoch();
        let cleanup = e.release_for_exit();
        if cfg!(target_os = "android") {
            cleanup.unwrap();
        } else {
            assert!(cleanup.unwrap_err().to_string().contains("proxy recovery is deferred"));
        }
        assert_eq!(std::fs::read(&marker).unwrap(), b"pending proxy change");
        assert!(!config.exists() && !compared.exists());
        assert!(!e.holding.load(std::sync::atomic::Ordering::Relaxed) && !e.held_tun.load(std::sync::atomic::Ordering::SeqCst));
        assert_ne!(e.stop_epoch(), epoch, "a connect in progress gives up");

        drop(run);
        std::fs::remove_file(marker).unwrap();
        // The fallback can still restore with the other locks held.
        e.release_for_exit().unwrap();
    }

    /// Disconnect does not wait for a connect that is stuck: the connect gives up quietly.
    #[tokio::test]
    async fn a_disconnect_cancels_a_connect_in_progress() {
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let task = tokio::spawn({
            let e = e.clone();
            async move { e.start_with(e.stop_epoch(), |_| std::future::pending::<crate::Result<(super::Running, super::Plan)>>()).await }
        });
        tokio::time::timeout(Duration::from_secs(5), async {
            while !e.status().busy {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the connect begins");
        tokio::time::timeout(Duration::from_secs(5), e.stop()).await.expect("disconnect does not wait").unwrap();
        tokio::time::timeout(Duration::from_secs(5), task).await.expect("the connect ends").unwrap().expect("quietly");
        let st = e.status();
        assert!(!st.busy && !st.running && st.error.is_none(), "{st:?}");
        assert!(e.run.lock().await.is_none());
    }

    /// While an update installs nothing connects; once it has failed, connecting works.
    #[tokio::test]
    async fn nothing_connects_while_kept_disconnected() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let kept = e.keep_disconnected();
        let other = e.keep_disconnected();
        e.stop().await.unwrap();
        drop(other);
        // A connect tried at the prompt must not wait behind the run lock and start later.
        let run = e.run.lock().await;
        tokio::time::timeout(std::time::Duration::from_secs(1), e.start()).await.expect("does not queue").expect("no start, no error");
        drop(run);
        let st = e.status();
        assert!(!st.busy && !st.running && st.error.is_none(), "{st:?}");
        drop(kept);
        assert!(e.start().await.is_err());
    }

    /// Unix: nothing else ends the cores after a forced exit. They are asked to quit, one
    /// that doesn't is killed, and a program that is none of ours is left alone.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_forced_exit_leaves_no_core_running() {
        use std::os::unix::process::ExitStatusExt;
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (cores, runtime) = (e.paths.cores_dir(), e.paths.runtime_dir());
        // Stand-ins under the cores' names: one quits when asked, one doesn't.
        let stand_in = |core, program: &str| {
            let at = crate::cores::binary_path(&cores, core);
            std::os::unix::fs::symlink(program, &at).unwrap();
            std::process::Command::new(at)
        };
        let start = |mut command: std::process::Command, pid_file: &str| {
            // None holds the test's output. The input is a pipe the test keeps open.
            use std::process::Stdio;
            let child = command.stdin(Stdio::piped()).stdout(Stdio::null()).stderr(Stdio::null()).spawn().unwrap();
            let at = runtime.join(pid_file);
            std::fs::create_dir_all(at.parent().unwrap()).unwrap();
            std::fs::write(at, child.id().to_string()).unwrap();
            child
        };
        let ready = dir.path().join("ready");
        let mut polite = stand_in(super::CoreKind::Mihomo, "/bin/sleep");
        polite.arg("30");
        let mut polite = start(polite, "main/mihomo/mihomo.pid");
        let mut stubborn = stand_in(super::CoreKind::Shoes, "/bin/sh");
        // It waits in the shell itself: a program it started would outlive it.
        stubborn.args(["-c", "trap '' TERM; : > \"$0\"; read -r _"]).arg(&ready);
        let mut stubborn = start(stubborn, "main/shoes.pid");
        // Another program under a number a pid file names.
        let mut other = start(std::process::Command::new("/bin/cat"), "tester/xray.pid");
        while !ready.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // The engine's locks are busy: nothing waits for them.
        let _run = e.run.lock().await;
        let _status = e.status.write().unwrap();
        let _settings = e.settings.write().unwrap();
        let started = std::time::Instant::now();
        let _ = e.release_for_exit();
        // The one that doesn't quit has its time, and on Linux all stays inside the 3
        // seconds a forced exit has there.
        let (grace, limit) = if cfg!(target_os = "linux") { (2000, 2900) } else { (3000, 4500) };
        let took = started.elapsed().as_millis();
        assert!((grace..limit).contains(&took), "{took} ms");
        let ended = |child: &mut std::process::Child| {
            for _ in 0..100 {
                if let Some(status) = child.try_wait().unwrap() {
                    return status.signal();
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let _ = child.kill();
            None
        };
        assert_eq!(ended(&mut polite), Some(libc::SIGTERM));
        assert_eq!(ended(&mut stubborn), Some(libc::SIGKILL));
        assert!(other.try_wait().unwrap().is_none(), "not one of ours");
        let _ = other.kill();
        let _ = other.wait();
    }

    /// A connect that began before a disconnect does not run after it (this is what keeps a
    /// disconnect in a restart's gap from being undone: `restart_at` hands its epoch to
    /// `start_at`), and a restart with nothing running starts nothing. A real restart
    /// needs a running core, so the gap itself is not exercised here.
    #[tokio::test]
    async fn a_connect_that_began_before_a_disconnect_does_not_run_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        // Without a profile any real start would fail with an error, so Ok means none began.
        let epoch = e.stop_epoch();
        e.stop().await.unwrap();
        e.restart_at(epoch).await.expect("no start, no error");
        e.start_at(epoch).await.expect("no start, no error");
        let st = e.status();
        assert!(!st.busy && !st.running && st.error.is_none(), "{st:?}");
        // From the current count on, a start really starts (and fails: no profile).
        assert!(e.start().await.is_err());
        assert!(!e.status().system_proxy_active);
    }
}

#[cfg(test)]
mod subscription_tests {
    use super::update_tests::{set, site};
    use super::{Engine, ProfileIndex, ProfilePatch, Source, update_retry_delay};
    use crate::store::Header;

    const FIRST: &str = "trojan://pw@a.example:443#First";
    const SECOND: &str = "trojan://pw@b.example:443#Second";

    #[tokio::test]
    async fn primary_credentials_follow_only_the_same_origin() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", FIRST);
        let id = e.add_profile(&format!("{base}/sub"), None).await.unwrap().id;
        for other in ["http://sub.example:443/b", "https://other.example/b", "https://sub.example:444/b"] {
            let patch = ProfilePatch {
                url: Some("https://sub.example/a".into()),
                headers: Some(vec![Header { name: "X-Token".into(), value: "private".into() }]),
                user_agent: Some("private-agent".into()),
                ..Default::default()
            };
            e.edit_profile(&id, patch).await.unwrap();
            let patch = ProfilePatch { url: Some("https://SUB.example:443/b".into()), ..Default::default() };
            let same = e.edit_profile(&id, patch).await.unwrap();
            assert!(matches!(same.source, Source::Remote { headers, user_agent: Some(ua), .. }
                if headers.len() == 1 && ua == "private-agent"));
            let patch = ProfilePatch { url: Some(other.into()), ..Default::default() };
            let changed = e.edit_profile(&id, patch).await.unwrap();
            assert!(matches!(&changed.source, Source::Remote { headers, user_agent: None, .. } if headers.is_empty()));
            assert_eq!(ProfileIndex::load(&e.paths).profiles[0], changed);
        }
    }

    #[tokio::test]
    async fn fallback_skips_unmergeable_clash_and_invalid_masque_endpoints() {
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", FIRST);
        let id = e.add_profile(&format!("{base}/sub"), None).await.unwrap().id;
        let patch = ProfilePatch { backup_urls: Some(vec![format!("{base}/backup")]), ..Default::default() };
        e.edit_profile(&id, patch).await.unwrap();
        set(&pages, "/backup", SECOND);

        let clash = "proxies:\n  - {name: A, type: trojan, server: a.example, port: 443, password: pw}\n";
        // The node parser sees a valid server. The merge detects the conflicting keys.
        let conflict = format!("{clash}listeners:\n  - {{name: A, NAME: B}}\n");
        assert_eq!(super::subscription::parse(&conflict).unwrap().nodes.len(), 1);
        set(&pages, "/sub", conflict);
        e.update_profile(&id).await.unwrap();
        assert_eq!(e.profile_content(&id).unwrap(), SECOND);

        // Only file presence is consulted. No core is started during validation.
        std::fs::write(e.paths.cores_dir().join(super::cores::binary_name(super::CoreKind::Xray)), []).unwrap();
        let masque = |settings| json!({"outbounds":[{"protocol":"masque", "settings":settings}]}).to_string();
        for settings in [
            json!({"port":443}), json!({"address":"a.example"}), json!({"address":" ", "port":443}),
            json!({"address":"bad host", "port":443}), json!({"address":12, "port":443}),
            json!({"address":"a.example", "port":0}), json!({"address":"a.example", "port":65536}),
            json!({"servers":[{"address":"a.example", "port":443}]}),
        ] {
            set(&pages, "/sub", masque(settings));
            e.update_profile(&id).await.unwrap();
            assert_eq!(e.profile_content(&id).unwrap(), SECOND);
        }
        for valid in [clash.to_string(), masque(json!({"address":"2001:db8::1", "port":443}))] {
            set(&pages, "/sub", valid.clone());
            e.update_profile(&id).await.unwrap();
            assert_eq!(e.profile_content(&id).unwrap(), valid);
        }
    }

    #[cfg(not(target_os = "android"))]
    #[tokio::test]
    async fn auto_fallback_requires_a_usable_server_after_helper_selection() {
        use super::{CoreKind, cores};

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        let xray = "vless://id@x.example:443?type=xhttp&path=/x#Xray";
        // An initial import can precede installation of the cores.
        set(&pages, "/first", xray);
        e.add_profile(&format!("{base}/first"), None).await.unwrap();
        set(&pages, "/sub", FIRST);
        let id = e.add_profile(&format!("{base}/sub"), None).await.unwrap().id;
        let patch = ProfilePatch { backup_urls: Some(vec![format!("{base}/mirror")]), ..Default::default() };
        let saved = e.edit_profile(&id, patch).await.unwrap();
        pages.lock().unwrap().remove("/sub");
        set(&pages, "/mirror", xray);
        assert!(e.update_profile(&id).await.is_err());
        assert_eq!(e.profile_content(&id).unwrap(), FIRST);
        assert_eq!(e.profiles().into_iter().find(|p| p.id == id).unwrap(), saved);

        let mixed = format!("{xray}\n{SECOND}");
        set(&pages, "/mirror", mixed.clone());
        e.update_profile(&id).await.unwrap();
        assert_eq!(e.profile_content(&id).unwrap(), mixed);

        std::fs::write(e.paths.cores_dir().join(cores::binary_name(CoreKind::Xray)), []).unwrap();
        for bad in [
            r#"{"outbounds":[{"protocol":"bogus"}]}"#,
            r#"{"outbounds":[{"protocol":"bogus","settings":{"address":"x.example","port":443}}]}"#,
            r#"{"outbounds":[{"protocol":"hysteria"}]}"#,
            r#"{"outbounds":[{"protocol":"trojan","settings":{"address":"a.example","port":443,"password":"pw"}},{"protocol":"bogus"}]}"#,
        ] {
            set(&pages, "/mirror", bad);
            assert!(e.update_profile(&id).await.is_err());
            assert_eq!(e.profile_content(&id).unwrap(), mixed);
        }
        set(&pages, "/mirror", xray);
        e.update_profile(&id).await.unwrap();
        assert_eq!(e.profile_content(&id).unwrap(), xray);
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn mixed_fallback_checks_every_raw_outbound_that_will_run() {
        use super::{CoreKind, CorePreference, cores, has_update_server, subscription};
        use serde_json::json;

        let dir = tempfile::tempdir().unwrap();
        let native = json!({"protocol":"trojan", "settings":{"address":"a.example", "port":443, "password":"pw"}});
        let mixed = |raw| subscription::parse(&json!({"outbounds":[native, raw]}).to_string()).unwrap().nodes;
        let auto = |nodes: &[super::Node]| has_update_server(nodes, CorePreference::Auto, dir.path());
        let unknown = mixed(json!({"protocol":"bogus", "settings":{"address":"x.example", "port":443}}));
        assert_eq!(unknown.len(), 2);
        // No sidecar, so only the native server reaches the generated config.
        assert!(auto(&unknown));
        std::fs::write(dir.path().join(cores::binary_name(CoreKind::Xray)), []).unwrap();
        let malformed = mixed(json!({"protocol":"masque", "settings":{"port":443}}));
        let valid = mixed(json!({"protocol":"masque", "settings":{"address":"x.example", "port":443}}));
        for core in [CorePreference::Auto, CorePreference::Xray] {
            assert!(!has_update_server(&unknown, core, dir.path()));
            assert!(!has_update_server(&malformed, core, dir.path()));
            assert!(has_update_server(&valid, core, dir.path()));
        }
        assert!(has_update_server(&unknown, CorePreference::Mihomo, dir.path()));
    }

    #[cfg(not(target_os = "android"))]
    #[test]
    fn fallback_allows_installed_or_on_demand_shoes() {
        use super::{CoreKind, CorePreference, cores, has_update_server, subscription};

        let dir = tempfile::tempdir().unwrap();
        let nodes = subscription::parse("naive+https://user:pw@a.example:443#N").unwrap().nodes;
        let usable = || has_update_server(&nodes, CorePreference::Auto, dir.path());
        assert_eq!(usable(), cores::available(CoreKind::Shoes));
        std::fs::write(dir.path().join(cores::binary_name(CoreKind::Shoes)), []).unwrap();
        assert!(usable());
        assert!(!has_update_server(&nodes, CorePreference::Mihomo, dir.path()));
    }

    #[tokio::test]
    async fn provider_links_are_withdrawn_and_checked_against_unused_mirrors() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        let link = "https://provider.example/help";
        let mirror = "https://mirror.example/sub?token=backup-secret";
        let body = format!("#support-url: {link}\n{FIRST}");
        set(&pages, "/sub", body.clone());
        let p = e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        assert_eq!(p.support_url.as_deref(), Some(link));
        let patch = ProfilePatch { backup_urls: Some(vec![mirror.into()]), ..Default::default() };
        e.edit_profile(&p.id, patch).await.unwrap();
        set(&pages, "/sub", SECOND);
        assert!(e.update_profile(&p.id).await.unwrap().support_url.is_none());
        set(&pages, "/sub", body.clone());
        assert_eq!(e.update_profile(&p.id).await.unwrap().support_url.as_deref(), Some(link));
        let reflected = "https://MIRROR.example:443/sub?token=backup-secret#help";
        set(&pages, "/sub", format!("#profile-web-page-url: {reflected}\n#announce: Try {reflected} instead\n{FIRST}"));
        let updated = e.update_profile(&p.id).await.unwrap();
        assert!(updated.support_url.is_none() && updated.announce.is_none());
        assert_eq!(ProfileIndex::load(&e.paths).profiles[0], updated);
        set(&pages, "/sub", body);
        e.update_profile(&p.id).await.unwrap();
        let patch = ProfilePatch { url: Some(format!("{base}/other")), ..Default::default() };
        assert!(e.edit_profile(&p.id, patch).await.unwrap().support_url.is_none());
    }

    #[tokio::test]
    async fn restore_scrubs_legacy_link_errors_and_reflected_mirrors_before_publication() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", FIRST);
        e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        let mut backup = crate::backup::read(&e.export_backup(None).unwrap(), None).unwrap();
        let p = &mut backup.profiles[0].profile;
        let Source::Remote { backup_urls, .. } = &mut p.source else { unreachable!() };
        let mirror = "https://mirror.example/private-path";
        backup_urls.push(mirror.into());
        p.name = format!("New subscription {mirror}");
        p.support_url = Some(mirror.into());
        p.announce = Some(format!("Try {mirror} instead"));
        let valid = "Line 4: invalid SOCKS link: bad port";
        p.warnings = vec!["socks://user:private@host:x: invalid SOCKS link: bad port `x`".into(), valid.into()];

        let restored = Engine::new(dir.path().join("restored")).unwrap();
        assert_eq!(restored.import_backup(backup, false).await.unwrap(), (1, 0));
        let p = &restored.profiles()[0];
        assert_eq!(p.name, "127.0.0.1");
        assert!(p.support_url.is_none() && p.announce.is_none());
        assert_eq!(p.warnings, ["Invalid share link", valid]);
        assert_eq!(ProfileIndex::load(&restored.paths).profiles[0], *p);
    }

    #[tokio::test]
    async fn index_failure_rolls_back_the_download_and_delays_retry() {
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", FIRST);
        let id = e.add_profile(&format!("{base}/sub"), None).await.unwrap().id;
        e.profiles.write().unwrap().get_mut(&id).unwrap().updated_at = 0;
        let previous = e.profiles();
        let path = e.paths.profile_body(&id);
        let bytes = fs::read(&path).unwrap();
        set(&pages, "/sub", format!("#support-url: https://provider.example/new\n#subscription-userinfo: upload=1; download=2; total=50\n{SECOND}"));
        let index = e.paths.profiles_index();
        fs::remove_file(&index).unwrap();
        fs::create_dir(&index).unwrap();
        assert!(e.update_profile(&id).await.is_err());
        assert_eq!(e.profiles(), previous);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let (count, at) = e.update_failures.lock().unwrap()[&id];
        assert_eq!(count, 1);
        assert!(e.profiles_due_at(at).is_empty());
        assert_eq!(e.profiles_due_at(at + update_retry_delay(count, 12)), std::slice::from_ref(&id));

        fs::remove_file(&path).unwrap();
        assert!(e.update_profile(&id).await.is_err());
        assert!(!path.exists());
        assert_eq!(e.profiles(), previous);
        assert_eq!(e.update_failures.lock().unwrap()[&id].0, 2);
        fs::remove_dir(&index).unwrap();
        e.update_profile(&id).await.unwrap();
        assert!(e.update_failures.lock().unwrap().is_empty());
        assert_eq!(ProfileIndex::load(&e.paths).profiles, e.profiles());
    }
}

#[cfg(test)]
mod update_tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use kova_core::options::GeoSource;

    use super::{COMPARED_PROVIDERS, ClashContent, CoreKind, CoreProcess, Engine, Front, ProviderRoute, REFUSED_PROVIDER, Running, next_run_id, runs_clash_config, update_retry_delay};
    use crate::store::{Header, now};

    pub(super) type Pages = Arc<std::sync::Mutex<HashMap<&'static str, String>>>;

    /// A server on this computer whose pages the test can change; others are a 404.
    pub(super) async fn site() -> (String, Pages) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", l.local_addr().unwrap());
        let pages = Pages::default();
        let served = pages.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let mut buf = vec![0; 4096];
                let n = s.read(&mut buf).await.unwrap_or(0);
                let request = String::from_utf8_lossy(&buf[..n]).into_owned();
                let page = served.lock().unwrap().get(request.split_whitespace().nth(1).unwrap_or_default()).cloned();
                let (status, body) = page.map_or(("404 Not Found", String::new()), |b| ("200 OK", b));
                let _ = s.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
            }
        });
        (base, pages)
    }

    pub(super) fn set(pages: &Pages, path: &'static str, body: impl Into<String>) {
        pages.lock().unwrap().insert(path, body.into());
    }

    /// Settings under which a test's reconnect touches nothing outside its folder.
    fn quiet_settings(e: &Engine) {
        let mut s = e.settings.write().unwrap();
        s.system_proxy = false;
        s.core.presets.clear();
        s.core.mixed_port = super::free_port().unwrap();
    }

    #[test]
    fn tun_is_passed_over_only_when_never_set_up_and_nothing_is_held() {
        let why = || "why".to_string();
        assert_eq!(super::without_tun(why(), true, false).unwrap(), "why");
        for (optional, held_tun) in [(false, false), (true, true), (false, true)] {
            assert_eq!(super::without_tun(why(), optional, held_tun).unwrap_err().to_string(), "why", "{optional} {held_tun}");
        }
    }

    /// A launch that brings up a harmless program as the core, with TUN or without, and
    /// decides as `launch` does when TUN can't be had (`unavailable`). `tun_failure` is
    /// what Mihomo has said about TUN by the time it answers.
    async fn fake_start(e: &Engine, tun: bool, unavailable: bool, tun_failure: Option<&str>) -> crate::Result<()> {
        fake_start_with(e, tun, unavailable, tun_failure, |_| {}).await
    }

    /// [`fake_start`], with `with` changing what the launch gives.
    async fn fake_start_with(e: &Engine, tun: bool, unavailable: bool, tun_failure: Option<&str>, with: impl FnOnce(&mut Running)) -> crate::Result<()> {
        use std::sync::atomic::Ordering::SeqCst;
        let launch = async {
            *e.tun_error.write().unwrap() = tun_failure.map(str::to_string);
            if unavailable {
                super::without_tun("no TUN".into(), true, e.held_tun.load(SeqCst))?;
            }
            #[cfg(windows)]
            let (bin, args) = (std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("PING.EXE"), ["-n", "60", "127.0.0.1"].as_slice());
            #[cfg(not(windows))]
            let (bin, args) = (std::path::PathBuf::from("/bin/sleep"), ["60"].as_slice());
            let core = CoreProcess::spawn("mihomo", &bin, args, &e.paths.runtime_dir(), &[], Arc::new(|_, _| {}))?;
            let mut run = Running { id: next_run_id(), front: Front::Local(core), front_kind: CoreKind::Mihomo, sidecar: None, shoes: None, protected_programs: Vec::new(), tasks: Vec::new(), api: None, nodes: Vec::new(), clash: None, live: None, known: Default::default(), metrics_port: 0, main_group: "Proxy".into(), stall: None, tun_active: tun && !unavailable, warning: None, probe: None, geodata: Default::default(), ended: false, unheard: false };
            with(&mut run);
            Ok((run, kova_core::compat::Plan { front: CoreKind::Mihomo, bridged: Vec::new(), dropped: Vec::new(), shoes: Vec::new() }))
        };
        e.start_with(e.stop_epoch(), |_| launch).await
    }

    #[tokio::test]
    async fn a_profile_change_during_launch_waits_for_the_published_run() {
        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        fake_start(&e, false, false, None).await.unwrap();
        let run = e.run.lock().await;
        e.set_status(|s| { s.running = false; s.busy = true; });
        let mut switch = std::pin::pin!(e.set_active_profile(super::COMBINED));
        assert!(futures_util::poll!(switch.as_mut()).is_pending());
        assert_eq!(e.settings().active_profile.as_deref(), Some(super::COMBINED));
        e.set_status(|s| { s.running = true; s.busy = false; });
        drop(run);
        // The new profile is empty. Restart must stop the previous core.
        assert!(switch.await.unwrap_err().to_string().contains("combined profiles have no servers"));
        assert!(!e.status().running);
    }

    #[tokio::test]
    async fn removing_the_last_included_profile_stops_the_combined_run() {
        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        let a = e.add_profile("trojan://pw@a.example:443#A", None).await.unwrap();
        let b = e.add_profile("trojan://pw@b.example:443#B", None).await.unwrap();
        e.settings.write().unwrap().combined_skip = vec![b.id];
        e.set_active_profile(super::COMBINED).await.unwrap();
        fake_start(&e, false, false, None).await.unwrap();
        e.remove_profile(&a.id).await.unwrap();
        assert!(!e.status().running);
        assert!(e.run_id().await.is_none());
    }

    #[tokio::test]
    async fn wifi_restores_a_clash_choice_without_an_auto_member() {
        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        let (base, pages) = site().await;
        let port = base.rsplit_once(':').unwrap().1.parse().unwrap();
        set(&pages, "/proxies", r#"{"proxies":{"GLOBAL":{"all":["Main"]},"Main":{"type":"Selector","now":"Home","all":["Other","Home","Mobile"]}}}"#);
        set(&pages, "/proxies/Main", "{}");
        e.settings.write().unwrap().mobile_server = Some("Mobile".into());
        fake_start_with(&e, false, false, None, |r| {
            r.main_group = "Main".into();
            r.api = Some(crate::mihomo_api::Mihomo::new(port, "test"));
        }).await.unwrap();
        for (saved, expected) in [(None, "Home"), (Some("Removed"), "Home"), (Some("Other"), "Other")] {
            if let Some(name) = saved {
                let key = e.selection_key("Main");
                e.settings.write().unwrap().selections.insert(key, name.into());
            }
            e.network_changed(true).await;
            let mut events = e.subscribe();
            e.network_changed(false).await;
            let mut restored = false;
            while let Ok(event) = events.try_recv() {
                restored |= matches!(event, super::Event::Notice { text } if text == format!("Wi-Fi: back to {expected}"));
            }
            assert!(restored, "saved choice: {saved:?}");
        }
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn stall_setting_saved_during_launch_is_applied_to_the_published_run() {
        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        fake_start(&e, false, false, None).await.unwrap();

        // Stage the old launch just before it publishes under the run lock.
        let mut run = e.run.lock().await;
        let launched = run.take().unwrap();
        e.set_status(|s| { s.running = false; s.busy = true; });
        let mut save = std::pin::pin!(e.apply_settings(|s| s.core.switch_on_stall = true));
        assert!(futures_util::poll!(save.as_mut()).is_pending());
        assert!(e.settings().core.switch_on_stall);
        *run = Some(launched);
        e.set_status(|s| { s.running = true; s.busy = false; });
        drop(run);

        // A restart is required to allocate listeners. This fixture has no
        // profile, so launch stops before looking for a core.
        assert_eq!(save.await.unwrap_err().to_string(), "Add a profile first");
        assert!(!e.status().running);
    }

    #[tokio::test]
    async fn repair_retries_requested_tun_even_after_watchdog_teardown() {
        for dropped in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let e = kill_switched(dir.path());
            e.settings.write().unwrap().kill_switch = false;
            e.settings.write().unwrap().core.tun.enabled = true;
            // The local fallback can be running without the requested TUN.
            fake_start(&e, true, !dropped, None).await.unwrap();
            let id = e.run_id().await.unwrap();
            let result = e.repair_service(async {
                assert!(e.run.try_lock().is_ok(), "setup must allow disconnects");
                if dropped {
                    e.take_down(id, "service stopped".into()).await;
                    assert!(!e.status().running);
                }
                Ok(())
            }).await;
            // Both paths must reach launch, which needs a profile.
            assert_eq!(result.unwrap_err().to_string(), "Add a profile first");
        }
    }

    #[tokio::test]
    async fn repair_respects_disconnect_and_never_replaces_a_new_run() {
        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        e.settings.write().unwrap().core.tun.enabled = true;
        e.repair_service(async { Ok(()) }).await.unwrap();
        fake_start(&e, true, false, None).await.unwrap();
        let id = e.run_id().await.unwrap();
        let failed = e.repair_service(async { Err::<(), _>(crate::Error::Other("setup failed".into())) }).await;
        assert!(failed.is_err());
        assert_eq!(e.run_id().await, Some(id));

        e.repair_service(async {
            e.settings.write().unwrap().core.tun.enabled = false;
            Ok(())
        }).await.unwrap();
        assert_eq!(e.run_id().await, Some(id));
        e.settings.write().unwrap().core.tun.enabled = true;

        let replacement = e.repair_service(async {
            assert!(e.run.try_lock().is_ok());
            e.take_down(id, "service stopped".into()).await;
            fake_start(&e, true, false, None).await?;
            Ok(e.run_id().await.unwrap())
        }).await.unwrap();
        assert_eq!(e.run_id().await, Some(replacement));

        e.repair_service(async {
            e.take_down(replacement, "service stopped".into()).await;
            e.disconnect().await
        }).await.unwrap();
        assert!(!e.status().running);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn stale_network_rules_leave_a_newer_run_and_its_mode_alone() {
        use kova_core::options::Mode;

        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        e.settings.write().unwrap().kill_switch = false;
        let (epoch, before_connect) = e.network_rule_target().await;
        fake_start(&e, false, false, None).await.unwrap();
        let (running_epoch, running) = e.network_rule_target().await;
        assert_eq!(running_epoch, epoch);
        assert!(running.is_some());
        let mode = e.settings().core.mode;

        // A newly started run must be protected even when the stop epoch is unchanged.
        e.stop_for_network(epoch, before_connect, || true).await.unwrap();
        e.set_network_routing_mode(epoch, before_connect, Mode::Direct, || true).await.unwrap();
        assert_eq!(e.network_rule_target().await, (epoch, running));
        assert!(e.status().running);
        assert_eq!(e.settings().core.mode, mode);

        // A stopped epoch must also be rejected when it names the current run.
        e.cancel_start();
        let next_epoch = e.stop_epoch();
        e.stop_for_network(epoch, running, || true).await.unwrap();
        e.set_network_routing_mode(epoch, running, Mode::Direct, || true).await.unwrap();
        assert_eq!(e.network_rule_target().await, (next_epoch, running));
        assert!(e.status().running);
        assert_eq!(e.settings().core.mode, mode);
        e.stop().await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn current_network_rules_respect_the_keep_disconnected_guard() {
        use kova_core::options::Mode;

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        quiet_settings(&e);
        let (epoch, run_id) = e.network_rule_target().await;
        let mode = e.settings().core.mode;
        let kept = e.keep_disconnected();
        e.stop_for_network(epoch, run_id, || true).await.unwrap();
        e.set_network_routing_mode(epoch, run_id, Mode::Direct, || true).await.unwrap();
        assert_eq!(e.stop_epoch(), epoch);
        assert_eq!(e.settings().core.mode, mode);

        drop(kept);
        e.set_network_routing_mode(epoch, run_id, Mode::Direct, || true).await.unwrap();
        assert_eq!(e.settings().core.mode, Mode::Direct);
        assert!(!e.status().running);
        e.stop_for_network(epoch, run_id, || true).await.unwrap();
        assert_eq!(e.stop_epoch(), epoch.wrapping_add(1));
        e.stop_for_network(epoch, run_id, || true).await.unwrap();
        assert_eq!(e.stop_epoch(), epoch.wrapping_add(1));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn network_mode_closes_only_captured_ids_without_holding_run_lock() {
        use std::time::Duration;

        use kova_core::options::Mode;
        use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};

        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        e.settings.write().unwrap().kill_switch = false;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = server.local_addr().unwrap().port();
        let (closing, started) = tokio::sync::oneshot::channel();
        let responder = tokio::spawn(async move {
            for (method, body) in [
                ("PUT /proxies/GLOBAL", "{}"),
                ("PATCH /configs", "{}"),
                ("GET /connections", r#"{"connections":[{"id":"proxied","chains":["Proxy"]},{"id":"kept","chains":["DIRECT"]}]}"#),
            ] {
                let (stream, _) = server.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim_end(), format!("{method} HTTP/1.1"));
                let mut length = 0;
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line.trim().is_empty() {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') && name.eq_ignore_ascii_case("content-length") {
                        length = value.trim().parse().unwrap();
                    }
                }
                stream.read_exact(&mut vec![0; length]).await.unwrap();
                let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                stream.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
            let (stream, _) = server.accept().await.unwrap();
            let mut stream = BufReader::new(stream);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            closing.send(line).unwrap();
            std::future::pending::<()>().await;
        });
        // Let startup select GLOBAL on the same mock and finish before changing mode.
        fake_start_with(&e, false, false, None, |r| r.api = Some(crate::mihomo_api::Mihomo::new(port, "test"))).await.unwrap();
        let (epoch, run_id) = e.network_rule_target().await;
        let transition = tokio::spawn({
            let e = e.clone();
            async move { e.set_network_routing_mode(epoch, run_id, Mode::Direct, || true).await }
        });
        let timeout = Duration::from_secs(5);
        let request = tokio::time::timeout(timeout, started).await.unwrap().unwrap();
        assert_eq!(request.trim_end(), "DELETE /connections/proxied HTTP/1.1");
        assert_eq!(tokio::time::timeout(timeout, e.network_rule_target()).await.unwrap(), (epoch, run_id));
        e.cancel_start();
        tokio::time::timeout(timeout, transition).await.unwrap().unwrap().unwrap();
        responder.abort();
        assert_eq!(e.settings().core.mode, Mode::Direct);
        assert!(e.status().running);
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_delayed_mode_patch_cannot_overwrite_the_new_desired_mode() {
        use kova_core::options::Mode;

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        quiet_settings(&e);
        fake_start(&e, false, false, None).await.unwrap();
        let epoch = e.stop_epoch();

        // A later mode selection is already saved by the time the earlier caller
        // acquires the shared lock. Fake running cores have no API and would have
        // to restart if the stale change tried to patch one.
        e.change_checked(|settings| settings.core.mode = Mode::Global).unwrap();
        let run = e.run.lock().await;
        let id = run.as_ref().unwrap().id;
        assert!(e.apply_current_mode(run, epoch, Mode::Direct).await.unwrap());
        assert_eq!(e.run_id().await, Some(id));
        assert_eq!(e.settings().core.mode, Mode::Global);
        e.stop().await.unwrap();
    }

    /// An engine with the kill switch on, for tests that drop connections.
    fn kill_switched(dir: &std::path::Path) -> Arc<Engine> {
        let e = Engine::new(dir).unwrap();
        quiet_settings(&e);
        e.settings.write().unwrap().kill_switch = true;
        std::fs::create_dir_all(e.paths.runtime_dir()).unwrap();
        // So a connect doesn't go looking for the routing data.
        std::fs::create_dir_all(e.paths.cores_dir()).unwrap();
        for f in crate::geodata::FILES {
            std::fs::write(e.paths.cores_dir().join(f), b"x").unwrap();
        }
        e
    }

    /// A connection that never had TUN comes back without it; one that had TUN does not.
    #[tokio::test]
    async fn only_a_dropped_connection_with_tun_must_come_back_with_it() {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};
        for (had_tun, failed_at_start) in [(false, None), (true, Some("TUN couldn't start")), (true, None)] {
            let dir = tempfile::tempdir().unwrap();
            let e = kill_switched(dir.path());
            fake_start(&e, had_tun, false, failed_at_start).await.unwrap();
            let id = e.run_id().await.unwrap();
            assert!(e.take_down(id, "the core ended".into()).await.is_some());
            let strict = had_tun && failed_at_start.is_none();
            assert!(e.holding.load(Relaxed));
            assert_eq!(e.held_tun.load(SeqCst), strict);

            let again = fake_start(&e, true, true, None).await;
            assert_eq!(again.is_err(), strict, "{had_tun} {failed_at_start:?}");
            assert_eq!(e.status().running, !strict);
            assert_eq!(e.holding.load(Relaxed), strict, "the hold stays until it is back");
            e.stop().await.unwrap();
            assert!(!e.holding.load(Relaxed) && !e.held_tun.load(SeqCst));
        }
    }

    /// While the kill switch holds for a connection with TUN, a reconnect whose TUN failed
    /// to start is no connection, and the hold stays.
    #[tokio::test]
    async fn a_held_reconnect_does_not_go_on_without_tun() {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};
        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        e.holding.store(true, Relaxed);
        e.held_tun.store(true, SeqCst);
        let err = fake_start(&e, true, false, Some("TUN couldn't start")).await.unwrap_err();
        assert_eq!(err.to_string(), "TUN couldn't start");
        assert!(e.run.lock().await.is_none() && !e.status().running);
        assert!(e.holding.load(Relaxed) && e.held_tun.load(SeqCst), "the hold stays");
    }

    /// Mihomo may say that TUN failed only after it answers: a connection brought back for
    /// one with TUN is then taken down, and the hold is back.
    #[tokio::test]
    async fn a_late_tun_failure_takes_a_brought_back_connection_down() {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};
        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        e.holding.store(true, Relaxed);
        e.held_tun.store(true, SeqCst);
        fake_start(&e, true, false, None).await.unwrap();
        assert!(e.status().running && !e.holding.load(Relaxed));
        e.log_sink(false)("mihomo", r#"time="x" level=error msg="Start TUN listening error: in use""#);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while e.status().running || e.run.lock().await.is_some() {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("taken down");
        assert!(e.holding.load(Relaxed) && e.held_tun.load(SeqCst));
        assert!(e.status().error.is_some_and(|why| why.contains("in use")));
        e.stop().await.unwrap();

        // An ordinary connection stays up with the warning.
        fake_start(&e, true, false, None).await.unwrap();
        e.log_sink(false)("mihomo", r#"time="x" level=error msg="Start TUN listening error: in use""#);
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(e.status().running && !e.status().tun_active);
        e.stop().await.unwrap();
    }

    /// A TUN that fails on every reconnect is tried fewer times each round, then no more.
    #[tokio::test]
    async fn a_tun_that_keeps_failing_is_not_tried_for_ever() {
        use std::sync::atomic::Ordering::{Relaxed, SeqCst};
        let dir = tempfile::tempdir().unwrap();
        let e = kill_switched(dir.path());
        e.holding.store(true, Relaxed);
        e.held_tun.store(true, SeqCst);
        for left in [2, 1, 0, 0] {
            fake_start(&e, true, false, None).await.unwrap();
            let id = e.run_id().await.unwrap();
            *e.tun_error.write().unwrap() = Some("TUN couldn't start".into());
            let dropped = e.take_down(id, "TUN couldn't start".into()).await.unwrap();
            assert_eq!(dropped.waits.len(), left);
        }
    }

    /// Make `e` hold a connection made from what the active profile gives now, as a
    /// launch records it. The "core" is a harmless program.
    async fn connected(e: &Engine) -> u64 {
        let (profile, body, nodes) = e.active().unwrap();
        let dir = e.paths.runtime_dir().join("main").join("mihomo");
        std::fs::create_dir_all(&dir).unwrap();
        let clash = if runs_clash_config(&profile) {
            let url = match &profile.source {
                crate::store::Source::Remote { url, .. } => Some(url.as_str()),
                _ => None,
            };
            let (config, files) = e.localize_providers(&body, &dir, ProviderRoute::Connect { via_proxy: false }, url).await;
            Some(ClashContent::of(&config, &files))
        } else {
            None
        };
        #[cfg(windows)]
        let (bin, args) = (std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("PING.EXE"), ["-n", "60", "127.0.0.1"].as_slice());
        #[cfg(not(windows))]
        let (bin, args) = (std::path::PathBuf::from("/bin/sleep"), ["60"].as_slice());
        let core = CoreProcess::spawn("mihomo", &bin, args, &dir, &[], Arc::new(|_, _| {})).unwrap();
        let id = next_run_id();
        let geodata = crate::geodata::installed(&e.paths.cores_dir());
        *e.run.lock().await = Some(Running { id, front: Front::Local(core), front_kind: CoreKind::Mihomo, sidecar: None, shoes: None, protected_programs: Vec::new(), tasks: Vec::new(), api: None, nodes, clash, live: None, known: Default::default(), metrics_port: 0, main_group: "Proxy".into(), stall: None, tun_active: false, warning: None, probe: None, geodata, ended: false, unheard: false });
        id
    }

    /// "Update now" reconnects only a connection that was started with other routing data
    /// than is installed afterwards. Without a core a reconnect fails here, on the proxy
    /// port, which the test's server holds.
    #[tokio::test]
    async fn update_now_reconnects_only_for_data_the_connection_has_not_loaded() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        quiet_settings(&e);
        e.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        let (base, pages) = site().await;
        // Files with the list every config names, and one that tells them apart. `at` is
        // what the server is asked for before their paths.
        let publish = |at: &str, mark: &str| {
            for path in ["/geoip.dat", "/geosite.dat"] {
                let list = |name: &str| [&[0x0a, name.len() as u8 + 2, 0x0a, name.len() as u8][..], name.as_bytes()].concat();
                set(&pages, format!("{at}{path}").leak(), String::from_utf8([list("private"), list(mark)].concat()).unwrap());
            }
        };
        let port: u16 = base.rsplit(':').next().unwrap().parse().unwrap();
        {
            let mut s = e.settings.write().unwrap();
            s.core.mixed_port = port;
            s.core.geodata = GeoSource::Custom { geoip: format!("{base}/geoip.dat"), geosite: format!("{base}/geosite.dat") };
        }
        publish("", "first");
        assert!(e.update_geodata().await.unwrap().changed, "the first download");
        assert!(!e.update_geodata().await.unwrap().changed, "the same again");

        // A connected engine downloads through its proxy port, which here is the server
        // too. From now on it only answers what a proxy is asked, the whole address: a
        // download that went anywhere else, even one passed on to it, finds nothing.
        pages.lock().unwrap().clear();
        publish(&base, "first");
        let up = async || {
            let id = connected(&e).await;
            e.set_status(|s| {
                s.running = true;
                s.mixed_port = port;
            });
            id
        };
        let reconnects = async |why: &str| {
            let refused = e.update_geodata().await.expect_err(why).to_string();
            assert!(refused.contains("is already used by"), "{why}: {refused}");
            assert!(e.run.lock().await.is_none(), "{why}");
        };
        let id = up().await;
        assert!(!e.update_geodata().await.unwrap().changed);
        assert_eq!(e.run_id().await, Some(id), "nothing changed");
        publish(&base, "changed");
        reconnects("changed upstream").await;

        up().await;
        publish(&base, "again");
        // As the background refresh does: installed, and the connection runs on.
        e.refresh_geodata_files(true).await.unwrap();
        reconnects("installed since the connect").await;

        up().await;
        e.run.lock().await.as_mut().unwrap().geodata = Default::default();
        reconnects("connected without the routing data").await;
    }

    /// What the server of [`blocked_routing_data`] does with a request.
    #[derive(Clone, Copy, PartialEq)]
    enum Answer {
        Hold,
        Fail,
        Serve,
    }

    struct Mirror {
        /// For a request that came straight to it, which it never serves.
        direct: tokio::sync::watch::Sender<Answer>,
        /// For one it got as a proxy, which asks for the whole address.
        proxied: tokio::sync::watch::Sender<Answer>,
        asked: Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Mirror {
        fn asked(&self, through_proxy: bool) -> usize {
            self.asked.lock().unwrap().iter().filter(|a| a.starts_with("http://") == through_proxy).count()
        }
    }

    /// Routing data whose one list beside the needed one is `mark`.
    fn routing_data(mark: &str) -> String {
        let list = |name: &str| [&[0x0a, name.len() as u8 + 2, 0x0a, name.len() as u8][..], name.as_bytes()].concat();
        String::from_utf8([list("private"), list(mark)].concat()).unwrap()
    }

    /// An engine with old routing data, whose chosen source is reached only through the
    /// proxy port. That port is the test's own server, in the settings and in the status,
    /// so nothing goes to another program's.
    async fn blocked_routing_data(dir: &std::path::Path) -> (Arc<Engine>, Mirror) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let (direct, from_direct) = tokio::sync::watch::channel(Answer::Fail);
        let (proxied, from_proxied) = tokio::sync::watch::channel(Answer::Serve);
        let mirror = Mirror { direct, proxied, asked: Default::default() };
        let asked = mirror.asked.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let (asked, from_direct, from_proxied) = (asked.clone(), from_direct.clone(), from_proxied.clone());
                tokio::spawn(async move {
                    let mut buf = vec![0; 4096];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let target = String::from_utf8_lossy(&buf[..n]).split_whitespace().nth(1).unwrap_or_default().to_string();
                    let mut answer = if target.starts_with("http://") { from_proxied } else { from_direct };
                    asked.lock().unwrap().push(target);
                    let Ok(answer) = answer.wait_for(|a| *a != Answer::Hold).await.map(|a| *a) else { return };
                    let (status, body) = if answer == Answer::Serve { ("200 OK", routing_data("new")) } else { ("404 Not Found", String::new()) };
                    let _ = s.write_all(format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                });
            }
        });
        let e = Engine::new(dir).unwrap();
        quiet_settings(&e);
        {
            let mut s = e.settings.write().unwrap();
            s.core.mixed_port = port;
            let base = format!("http://127.0.0.1:{port}");
            s.core.geodata = GeoSource::Custom { geoip: format!("{base}/geoip.dat"), geosite: format!("{base}/geosite.dat") };
        }
        e.set_status(|s| s.mixed_port = port);
        // Short, so that no test waits for it.
        e.geodata_settle_ms.store(20, std::sync::atomic::Ordering::Relaxed);
        std::fs::create_dir_all(e.paths.runtime_dir()).unwrap();
        std::fs::create_dir_all(e.paths.cores_dir()).unwrap();
        for f in crate::geodata::FILES {
            std::fs::write(e.paths.cores_dir().join(f), routing_data("old")).unwrap();
        }
        (e, mirror)
    }

    fn has_new_routing_data(e: &Engine) -> bool {
        crate::geodata::FILES.iter().all(|f| std::fs::read(e.paths.cores_dir().join(f)).is_ok_and(|d| d == routing_data("new").as_bytes()))
    }

    async fn until(what: &str, done: impl Fn() -> bool) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect(what);
    }

    /// Wait for what the connection that is up started beside its core to be over.
    async fn settled(e: &Engine) {
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !e.run.lock().await.as_ref().unwrap().tasks.iter().all(|t| t.is_finished()) {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the retry ends");
    }

    async fn connect(e: &Engine) {
        fake_start(e, false, false, None).await.unwrap();
    }

    /// A routing-data update that failed doesn't wait out its hour once a connection that
    /// can fetch the data is up.
    #[tokio::test]
    async fn blocked_routing_data_is_fetched_soon_after_connecting() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        e.refresh_geodata_files(false).await.expect_err("blocked without a connection");
        assert!(!e.geodata_due(), "the background updater waits an hour");
        assert!(e.geodata_info().update_failed);

        let mut events = e.subscribe();
        connect(&e).await;
        let id = e.run_id().await.unwrap();
        until("the data is updated", || has_new_routing_data(&e)).await;
        settled(&e).await;
        assert!(!e.geodata_info().update_failed);
        assert!(std::iter::from_fn(|| events.try_recv().ok()).any(|ev| matches!(ev, crate::engine::Event::Geodata)), "the card is told");
        assert_eq!(e.run_id().await, Some(id), "no reconnect");
        assert_eq!(mirror.asked(true), 2, "each file once");
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_direct_update_still_under_way_at_the_connect_is_retried_too() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        mirror.direct.send_replace(Answer::Hold);
        let direct = tokio::spawn({
            let e = e.clone();
            async move { e.refresh_geodata_files(false).await.map(drop) }
        });
        until("the direct update asks", || mirror.asked(false) == 1).await;
        connect(&e).await;
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert_eq!(mirror.asked(true), 0, "it waits for the update under way");
        mirror.direct.send_replace(Answer::Fail);
        direct.await.unwrap().expect_err("blocked");
        until("the data is updated", || has_new_routing_data(&e)).await;
        e.stop().await.unwrap();
    }

    /// A flapping connection must not download the data again and again.
    #[tokio::test]
    async fn a_failed_update_is_retried_through_one_connection_only() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        mirror.proxied.send_replace(Answer::Fail);
        e.refresh_geodata_files(false).await.expect_err("blocked");
        for _ in 0..3 {
            connect(&e).await;
            settled(&e).await;
            assert_eq!(mirror.asked(true), 1);
            assert!(e.geodata_info().update_failed && !e.geodata_due(), "back to the hourly schedule");
            e.stop().await.unwrap();
        }
        // The next failure has its own.
        e.refresh_geodata_files(false).await.expect_err("blocked");
        connect(&e).await;
        settled(&e).await;
        assert_eq!(mirror.asked(true), 2);
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_retry_cut_off_with_its_connection_goes_to_the_next() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        e.refresh_geodata_files(false).await.expect_err("blocked");
        mirror.proxied.send_replace(Answer::Hold);
        // A disconnect while it downloads.
        connect(&e).await;
        until("the retry asks", || mirror.asked(true) == 1).await;
        e.stop().await.unwrap();

        // A core that ends while it downloads, which the watchdog has not seen yet.
        connect(&e).await;
        until("the retry asks", || mirror.asked(true) == 2).await;
        #[cfg(windows)]
        let (bin, args) = (std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join("cmd.exe"), ["/c", "exit"]);
        #[cfg(not(windows))]
        let (bin, args) = (std::path::PathBuf::from("/bin/sh"), ["-c", "exit"]);
        let gone = tempfile::tempdir().unwrap();
        let mut core = CoreProcess::spawn("mihomo", &bin, &args, gone.path(), &[], Arc::new(|_, _| {})).unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while core.exited().is_none() {
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the core ends");
        e.run.lock().await.as_mut().unwrap().front = Front::Local(core);
        mirror.proxied.send_replace(Answer::Fail);
        settled(&e).await;
        e.stop().await.unwrap();

        mirror.proxied.send_replace(Answer::Serve);
        connect(&e).await;
        until("the data is updated", || has_new_routing_data(&e)).await;
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_queued_retry_never_uses_a_connection_that_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        e.refresh_geodata_files(false).await.expect_err("blocked");
        // Long enough for a retry to have stayed up and to wait for the lock.
        let queue = || tokio::time::sleep(std::time::Duration::from_millis(100));
        let busy = e.geodata_lock.lock().await;
        connect(&e).await;
        queue().await;
        // A disconnect that still waits for its turn.
        e.cancel_start();
        drop(busy);
        settled(&e).await;
        assert_eq!(mirror.asked(true), 0);
        e.stop().await.unwrap();

        // One disconnected, and one that replaced it: only the one up is used, once.
        let busy = e.geodata_lock.lock().await;
        connect(&e).await;
        queue().await;
        e.stop().await.unwrap();
        connect(&e).await;
        queue().await;
        drop(busy);
        until("the data is updated", || has_new_routing_data(&e)).await;
        settled(&e).await;
        assert_eq!(mirror.asked(true), 2, "each file once");
        e.stop().await.unwrap();
    }

    /// Fail the request the server holds. Returns the routing data's lock, taken as the
    /// try that asked gives it up, so that nothing asks again before the caller lets go.
    async fn fail_held<'a>(e: &'a Engine, mirror: &Mirror) -> tokio::sync::MutexGuard<'a, ()> {
        let mut next = std::pin::pin!(e.geodata_lock.lock());
        assert!(futures_util::poll!(next.as_mut()).is_pending(), "a try is under way");
        mirror.proxied.send_replace(Answer::Fail);
        tokio::time::timeout(std::time::Duration::from_secs(10), next).await.expect("the try ends")
    }

    /// A controller of the test's own that takes whatever it is asked, and a connection
    /// that has it.
    async fn connect_with_controller(e: &Engine) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let _ = s.read(&mut [0; 4096]).await;
                    let _ = s.write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n").await;
                });
            }
        });
        fake_start_with(e, false, false, None, |r| r.api = Some(crate::mihomo_api::Mihomo::new(port, "secret"))).await.unwrap();
    }

    #[tokio::test]
    async fn a_connection_must_stay_up_a_moment_before_it_retries() {
        use std::sync::atomic::Ordering::Relaxed;
        let fresh = tempfile::tempdir().unwrap();
        let settle = Engine::new(fresh.path()).unwrap().geodata_settle_ms.load(Relaxed);
        assert!((5_000..=30_000).contains(&settle), "a moment, and well under a minute: {settle} ms");

        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        e.refresh_geodata_files(false).await.expect_err("blocked");
        e.geodata_settle_ms.store(3_600_000, Relaxed);
        for _ in 0..5 {
            connect(&e).await;
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            e.stop().await.unwrap();
        }
        assert_eq!(mirror.asked(true), 0);
        assert_eq!(e.geodata_failure(&e.settings().core.geodata).unwrap().tries, super::GEODATA_TRIES, "none used up");
    }

    /// A link that keeps dropping must not download the data for ever.
    #[tokio::test]
    async fn retries_cut_off_with_their_connections_are_limited() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        e.refresh_geodata_files(false).await.expect_err("blocked");
        mirror.proxied.send_replace(Answer::Hold);
        for n in 1..=3 {
            connect(&e).await;
            until("the retry asks", || mirror.asked(true) == n).await;
            e.stop().await.unwrap();
        }
        for _ in 0..3 {
            connect(&e).await;
            settled(&e).await;
            assert_eq!(mirror.asked(true), 3);
            e.stop().await.unwrap();
        }
        assert!(e.geodata_info().update_failed && !e.geodata_due(), "back to the hourly schedule");
        // The next failure has its own.
        e.refresh_geodata_files(false).await.expect_err("blocked");
        connect(&e).await;
        until("the retry asks", || mirror.asked(true) == 4).await;
        e.stop().await.unwrap();
    }

    /// A connect that went on while Mihomo still closed what came in: a try then would
    /// only fail.
    #[tokio::test]
    async fn a_retry_waits_for_mihomo_to_carry_traffic() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        e.refresh_geodata_files(false).await.expect_err("blocked");
        let probe = super::ready::Probe::new(&[7890]).await.unwrap();
        let tunnel = probe.tunnel();
        // Stand in for Mihomo's end of the tunnel.
        let l = tokio::net::TcpListener::bind(("127.0.0.1", tunnel.port)).await.unwrap();
        let (carries, looks) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicUsize::new(0)));
        let (on, seen) = (carries.clone(), looks.clone());
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let through = on.load(SeqCst);
                seen.fetch_add(1, SeqCst);
                if through {
                    tokio::spawn(async move {
                        let mut to = tokio::net::TcpStream::connect(("127.0.0.1", tunnel.target)).await.unwrap();
                        let _ = tokio::io::copy_bidirectional(&mut s, &mut to).await;
                    });
                }
            }
        });
        fake_start_with(&e, false, false, None, |r| r.probe = Some(Arc::new(probe))).await.unwrap();
        until("it is looked at again and again", || looks.load(SeqCst) >= 4).await;
        assert_eq!(mirror.asked(true), 0);
        assert_eq!(e.geodata_failure(&e.settings().core.geodata).unwrap().tries, super::GEODATA_TRIES, "none used up");
        carries.store(true, SeqCst);
        until("the data is updated", || has_new_routing_data(&e)).await;
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_retry_that_a_change_cut_off_is_made_again() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        e.refresh_geodata_files(false).await.expect_err("blocked");
        mirror.proxied.send_replace(Answer::Hold);
        connect_with_controller(&e).await;
        let id = e.run_id().await.unwrap();
        until("the retry asks", || mirror.asked(true) == 1).await;
        // A new routing mode closes the connections, the download's among them.
        let mut s = e.settings();
        s.core.mode = kova_core::options::Mode::Global;
        e.update_settings(s).await.unwrap();
        let next = fail_held(&e, &mirror).await;
        mirror.proxied.send_replace(Answer::Serve);
        drop(next);
        until("the data is updated", || has_new_routing_data(&e)).await;
        assert_eq!(e.run_id().await, Some(id));
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn retries_that_changes_keep_cutting_off_are_limited() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        e.refresh_geodata_files(false).await.expect_err("blocked");
        mirror.proxied.send_replace(Answer::Hold);
        connect_with_controller(&e).await;
        for n in 1..=3 {
            until("the retry asks", || mirror.asked(true) == n).await;
            e.close_all_connections().await.unwrap();
            let next = fail_held(&e, &mirror).await;
            mirror.proxied.send_replace(Answer::Hold);
            drop(next);
        }
        settled(&e).await;
        assert_eq!(mirror.asked(true), 3);
        assert!(e.geodata_info().update_failed && !e.geodata_due());
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn only_data_that_is_due_and_not_fetched_otherwise_is_retried() {
        let dir = tempfile::tempdir().unwrap();
        let (e, mirror) = blocked_routing_data(dir.path()).await;
        let source = e.settings().core.geodata;
        // "Update now" failed, while the data in place is current.
        let marker = crate::geodata::Marker { source: source.id(), verified: false, updated_at: crate::store::now() };
        std::fs::write(e.paths.cores_dir().join("geodata.json"), serde_json::to_vec(&marker).unwrap()).unwrap();
        e.update_geodata().await.expect_err("blocked");
        connect(&e).await;
        settled(&e).await;
        assert_eq!(mirror.asked(true), 0);
        assert!(e.geodata_info().update_failed);
        e.stop().await.unwrap();

        // A failure says nothing about another source.
        e.settings.write().unwrap().core.geodata = GeoSource::Runetfreedom;
        assert!(!e.geodata_info().update_failed && e.geodata_due());
        e.settings.write().unwrap().core.geodata = source;

        // Without any data, a connection fetches it its own way, and only that way.
        for f in crate::geodata::FILES {
            std::fs::remove_file(e.paths.cores_dir().join(f)).unwrap();
        }
        let _ = std::fs::remove_dir_all(e.paths.cores_dir().join("geodata-cache"));
        e.refresh_geodata_files(false).await.expect_err("blocked");
        mirror.proxied.send_replace(Answer::Fail);
        connect(&e).await;
        until("the data is asked for", || mirror.asked(true) == 1).await;
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert_eq!(mirror.asked(true), 1);
        assert!(e.run.lock().await.as_ref().unwrap().tasks.is_empty());
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn specific_rules_fall_back_after_a_subscription_update() {
        use super::{CorePreference, PROXY, Rule, RuleKind, RuntimeOptions, gen_xray};

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        quiet_settings(&e);
        let (base, pages) = site().await;
        set(&pages, "/sub", "trojan://pw@a.example:443#Same\ntrojan://pw@b.example:443#Same\n");
        let p = e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        let choices = e.rule_servers().unwrap();
        assert_eq!(choices.len(), 2);
        let (picked, label) = choices.iter().find(|(_, name)| name.as_str() == "Same 2").unwrap();
        let server = format!("{picked}/{label}");
        let mut settings = e.settings();
        settings.core.custom_rules = vec![
            Rule { kind: RuleKind::Domain, value: "site.example".into(), target: PROXY.into(), server: Some(server.clone()), disabled: false, note: None, group: None },
            Rule { kind: RuleKind::ProcessName, value: "game.exe".into(), target: PROXY.into(), server: Some(server.clone()), disabled: false, note: None, group: None },
        ];
        e.update_settings(settings).await.unwrap();

        let configs = |name: Option<&str>| {
            let (profile, body, nodes) = e.active().unwrap();
            let opts = RuntimeOptions { rule_profile: profile.id, ..e.settings().core };
            let plan = super::compat::plan(&nodes, CorePreference::Auto);
            let mihomo = super::mihomo_config(profile.format, &body, &nodes, &plan, &Default::default(), &opts, false).unwrap();
            let xray = gen_xray::full(&nodes, &super::Selection::Auto, &opts);
            let expected = name.unwrap_or(PROXY);
            assert!(mihomo.contains(&format!("DOMAIN,site.example,{expected}")), "{mihomo}");
            assert!(mihomo.contains(&format!("PROCESS-NAME,game.exe,{expected}")), "{mihomo}");
            let json: serde_json::Value = serde_json::from_str(&xray).unwrap();
            for rule in &json["routing"]["rules"].as_array().unwrap()[..2] {
                if let Some(name) = name {
                    assert_eq!(rule["outboundTag"], format!("node:{name}"));
                } else {
                    assert_eq!(rule["balancerTag"], kova_core::options::AUTO);
                }
            }
        };
        configs(Some("Same 2"));

        // Removing the first server changes the remaining server's generated name.
        set(&pages, "/sub", "trojan://pw@b.example:443#Same\n");
        e.update_profile(&p.id).await.unwrap();
        assert_eq!(e.rule_servers().unwrap()[picked], "Same");
        configs(Some("Same"));

        // Distinct names cannot disambiguate identical connection settings.
        set(&pages, "/sub", "trojan://pw@b.example:443#Same\ntrojan://pw@b.example:443#Alias\n");
        e.update_profile(&p.id).await.unwrap();
        assert!(!e.rule_servers().unwrap().contains_key(picked));
        configs(None);

        // A different server can reuse the saved name.
        set(&pages, "/sub", "trojan://pw@a.example:443#Same%202\n");
        e.update_profile(&p.id).await.unwrap();
        assert!(!e.rule_servers().unwrap().contains_key(picked));
        assert!(e.settings().core.custom_rules.iter().all(|r| r.target == PROXY && r.server.as_deref() == Some(server.as_str())));
        configs(None);
    }

    fn xray_tls_import(name: &str, protocol: &str) -> String {
        serde_json::json!({"outbounds": [{
            "tag": name, "protocol": protocol, "settings": {
                "address": "example.com", "port": 443, "password": "test", "id": "b831381d-6324-4d53-ad4f-8cda48b30811"
            },
            "streamSettings": {"security": "tls", "tlsSettings": {
                "serverName": "example.com", "disableSystemRoot": true, "certificates": [
                    {"usage": "verify", "certificate": ["test root"]},
                    {"usage": "encipherment", "certificate": ["test client"], "key": ["test key"]},
                    {"certificateFile": "some-file.pem"}
                ]
            }}
        }]}).to_string()
    }

    #[tokio::test]
    async fn local_xray_consent_controls_the_generated_outbound() {
        use super::{ProfileImport, gen_xray};
        use kova_core::{RuntimeOptions, compat};
        use serde_json::Value;

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        for protocol in ["vless", "trojan"] {
            let source = xray_tls_import(protocol, protocol);
            for allow in [true, false] {
                let ProfileImport::NeedsConsent(preview) = e.begin_profile_import(&source, None).await.unwrap() else {
                    panic!("the inline certificates need consent");
                };
                assert_eq!(preview.authorities(), 2);
                let profile = e.finish_profile_import(preview, allow).await.unwrap();
                let body = e.profile_content(&profile.id).unwrap();
                let nodes = e.stored_profile_nodes(&profile.id).unwrap();
                let plan = compat::plan(&nodes, compat::CorePreference::Auto);
                assert_eq!(plan.needs_sidecar(), allow);
                let approved_xray_authorities = e.approved_xray_body(&profile, &body);
                assert_eq!(approved_xray_authorities, allow);
                let opts = RuntimeOptions { approved_xray_authorities, ..Default::default() };
                let mut configs = vec![gen_xray::full(&nodes, &gen_xray::Selection::Auto, &opts)];
                if plan.needs_sidecar() {
                    configs.push(gen_xray::sidecar(&[(&nodes[0], 1234)], &opts));
                }
                for config in configs {
                    let config: Value = serde_json::from_str(&config).unwrap();
                    let outbound = &config["outbounds"][0];
                    assert_eq!(outbound["protocol"], protocol);
                    let tls = &outbound["streamSettings"]["tlsSettings"];
                    assert_eq!(tls["serverName"], "example.com");
                    if allow {
                        assert_eq!(tls["certificates"].as_array().unwrap().len(), 2);
                        assert_eq!(tls["disableSystemRoot"], true);
                    } else {
                        assert!(tls.get("certificates").is_none());
                        assert!(tls.get("disableSystemRoot").is_none());
                    }
                    assert!(!config.to_string().contains("some-file.pem"));
                }
            }
        }
    }

    #[tokio::test]
    async fn legacy_xray_bodies_keep_their_core_and_cannot_gain_unapproved_trust() {
        use super::{ProfileImport, gen_xray};
        use kova_core::{RuntimeOptions, compat};

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let source = xray_tls_import("Legacy", "trojan");
        let legacy = e.add_profile(&source, None).await.unwrap();
        // A pre-consent release stored the original text without a separate approval.
        e.paths.write_body(&legacy.id, &source).unwrap();
        drop(e);

        let e = Engine::new(dir.path()).unwrap();
        let (profile, body, nodes) = e.active().unwrap();
        assert_eq!(body, source);
        assert!(!compat::plan(&nodes, compat::CorePreference::Auto).needs_sidecar());
        let approved_xray_authorities = e.approved_xray_body(&profile, &body);
        assert!(!approved_xray_authorities);
        let opts = RuntimeOptions { own_profile: true, approved_xray_authorities, ..Default::default() };
        let config = gen_xray::full(&nodes, &gen_xray::Selection::Auto, &opts);
        assert!(!config.contains("certificates") && !config.contains("disableSystemRoot"));

        let ProfileImport::NeedsConsent(preview) = e.begin_profile_import(&source, None).await.unwrap() else { panic!("expected a review") };
        let approved = e.finish_profile_import(preview, true).await.unwrap();
        drop(e);

        let e = Engine::new(dir.path()).unwrap();
        assert!(e.approved_xray_body(&approved, &source));
        e.save_profile_content(&approved.id, &source).await.unwrap();
        assert!(e.approved_xray_body(&approved, &source));
        let edited = xray_tls_import("Edited", "trojan");
        e.save_profile_content(&approved.id, &edited).await.unwrap();
        assert!(!e.approved_xray_body(&approved, &edited));
        e.save_profile_content(&approved.id, &source).await.unwrap();
        assert!(!e.approved_xray_body(&approved, &source));
        assert!(!compat::plan(&e.stored_profile_nodes(&approved.id).unwrap(), compat::CorePreference::Auto).needs_sidecar());
    }

    #[tokio::test]
    async fn restoring_a_backup_requires_xray_approval_on_this_device() {
        use super::ProfileImport;
        use kova_core::compat;

        let from_dir = tempfile::tempdir().unwrap();
        let from = Engine::new(from_dir.path()).unwrap();
        let body = xray_tls_import("Backup", "trojan");
        let ProfileImport::NeedsConsent(preview) = from.begin_profile_import(&body, None).await.unwrap() else { panic!("expected a review") };
        from.finish_profile_import(preview, true).await.unwrap();
        let backup = from.export_backup(None).unwrap();

        for allow in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let to = Engine::new(dir.path()).unwrap();
            let restore = crate::backup::read(&backup, None).unwrap().prepare_restore().unwrap();
            assert_eq!(restore.authorities(), 2);
            assert_eq!(to.restore_backup(restore, false, allow).await.unwrap(), (1, 0));
            let (profile, body, nodes) = to.active().unwrap();
            assert_eq!(to.approved_xray_body(&profile, &body), allow);
            assert_eq!(compat::plan(&nodes, compat::CorePreference::Auto).needs_sidecar(), allow);
        }
    }

    #[tokio::test]
    async fn a_remote_xray_import_and_refresh_store_no_inline_tls_certificates() {
        use crate::engine::ProfileImport;
        use kova_core::subscription::Format;

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", xray_tls_import("First", "vless"));
        let ProfileImport::Added(profile) = e.begin_profile_import(&format!("{base}/sub"), None).await.unwrap() else {
            panic!("a remote profile cannot ask to install roots");
        };
        assert_eq!(profile.format, Format::Xray);
        assert!(!e.profile_content(&profile.id).unwrap().contains("certificates"));
        assert_eq!(e.profile_nodes(&profile.id).unwrap()[0].name, "First");

        set(&pages, "/sub", xray_tls_import("Refreshed", "trojan"));
        e.update_profile(&profile.id).await.unwrap();
        let stored = e.profile_content(&profile.id).unwrap();
        assert!(!stored.contains("certificates") && !stored.contains("disableSystemRoot"));
        assert!(stored.contains("serverName"));
        let nodes = kova_core::subscription::parse(&stored).unwrap().nodes;
        let effective = super::gen_xray::full(&nodes, &super::gen_xray::Selection::Auto, &kova_core::RuntimeOptions::default());
        assert!(!effective.contains("certificates") && !effective.contains("disableSystemRoot"));
        assert_eq!(e.profile_nodes(&profile.id).unwrap()[0].name, "Refreshed");
    }

    #[tokio::test]
    async fn an_update_reconnects_only_when_the_servers_changed() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        quiet_settings(&e);
        let (base, pages) = site().await;
        set(&pages, "/sub", "trojan://pw@a.example:443#A\n");
        let p = e.add_profile(&format!("{base}/sub"), Some("sub".into())).await.unwrap();
        // Routing data in place, so the reconnect below doesn't try to download it.
        for f in crate::geodata::FILES {
            std::fs::write(e.paths.cores_dir().join(f), b"x").unwrap();
        }
        let id = connected(&e).await;

        // The same servers; the traffic figures and the time of the update are new.
        set(&pages, "/sub", "#subscription-userinfo: upload=1; download=2; total=3; expire=4\n# fetched again\ntrojan://pw@a.example:443#A\n");
        e.profiles.write().unwrap().get_mut(&p.id).unwrap().updated_at = 0;
        let updated = e.update_profile(&p.id).await.unwrap();
        assert!(updated.updated_at > 0);
        assert_eq!(updated.usage.map(|u| u.total), Some(3));
        assert_eq!(e.run_id().await, Some(id), "the connection is left alone");

        // Another server: a reconnect, which fails here for want of a core.
        set(&pages, "/sub", "trojan://pw@b.example:443#A\n");
        e.update_profile(&p.id).await.expect_err("it tried to reconnect");
        assert_eq!(e.run_id().await, None);
    }

    #[tokio::test]
    async fn changed_rules_and_provider_servers_count_as_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        let config = |rule: &str| format!("proxy-providers:\n  Mine: {{type: http, url: '{base}/p', interval: 3600}}\nproxy-groups:\n  - {{name: Sel, type: select, use: [Mine]}}\nrules:\n  - {rule}\n");
        let provider = |host: &str| format!("proxies:\n  - {{name: P, type: socks5, server: {host}, port: 1080}}\n");
        set(&pages, "/sub", config("MATCH,Sel"));
        set(&pages, "/p", provider("a.example"));
        let p = e.add_profile(&format!("{base}/sub"), Some("clash".into())).await.unwrap();
        let id = connected(&e).await;
        let used = e.run.lock().await.as_ref().map(|r| (r.nodes.clone(), r.clash.clone())).unwrap();
        assert!(used.1.as_ref().is_some_and(|c| c.providers.len() == 1));
        let changed = || async { e.content_changed(&used.0, used.1.as_ref()).await.map(|c| c.changed()) };

        assert!(!changed().await.unwrap());
        // Comments and layout don't count, in the config or in a provider's list.
        set(&pages, "/p", format!("# at 12:00\n{}", provider("a.example")));
        e.paths.write_body(&p.id, &format!("# at 12:00\n{}\n\n", config("MATCH,Sel"))).unwrap();
        assert!(!changed().await.unwrap());
        e.update_profile(&p.id).await.unwrap();
        assert_eq!(e.run_id().await, Some(id));
        // A provider that doesn't answer keeps the servers it gave before.
        pages.lock().unwrap().remove("/p");
        assert!(!changed().await.unwrap());
        set(&pages, "/p", provider("a.example"));
        // A rule alone.
        e.paths.write_body(&p.id, &config("MATCH,DIRECT")).unwrap();
        assert!(changed().await.unwrap());
        e.paths.write_body(&p.id, &config("MATCH,Sel")).unwrap();
        assert!(!changed().await.unwrap());
        // The provider's servers alone.
        set(&pages, "/p", provider("b.example"));
        assert!(changed().await.unwrap());
        let kept = e.paths.runtime_dir().join("main").join("mihomo").join(kova_core::gen_mihomo::provider_file("Mine"));
        assert!(std::fs::read_to_string(kept).unwrap().contains("b.example"));
        // Nothing is left of the downloads made to compare.
        assert!(std::fs::read_dir(e.paths.runtime_dir()).unwrap().flatten().all(|f| !f.file_name().to_string_lossy().starts_with(".update.")));
        e.stop().await.unwrap();
    }

    /// A Clash profile from `site` with one provider, "Mine", at `provider`, and a
    /// connection made from it; returns what that connection took.
    async fn with_provider(e: &Engine, base: &str, pages: &Pages, provider: &str) -> (Vec<kova_core::model::Node>, Option<ClashContent>) {
        set(pages, "/sub", format!("proxy-providers:\n  Mine: {{type: http, url: '{provider}', interval: 3600}}\nproxy-groups:\n  - {{name: Sel, type: select, use: [Mine]}}\nrules:\n  - MATCH,Sel\n"));
        e.add_profile(&format!("{base}/sub"), Some("clash".into())).await.unwrap();
        connected(e).await;
        e.run.lock().await.as_ref().map(|r| (r.nodes.clone(), r.clash.clone())).unwrap()
    }

    const SERVER_A: &str = "proxies:\n  - {name: P, type: socks5, server: a.example, port: 1080}\n";

    /// While connected, a provider is not asked for through Kova's proxy, where the check
    /// for names that lead to this computer doesn't reach, even when it can't be reached
    /// directly.
    #[tokio::test]
    async fn comparing_an_update_never_goes_through_the_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        // On the subscription's host, so allowed, and nothing listens there.
        let (nodes, clash) = with_provider(&e, &base, &pages, "http://127.0.0.1:1/p").await;
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = proxy.local_addr().unwrap().port();
        e.set_status(|s| {
            s.running = true;
            s.mixed_port = port;
        });
        assert!(!e.content_changed(&nodes, clash.as_ref()).await.unwrap().changed());
        assert!(tokio::time::timeout(std::time::Duration::from_millis(300), proxy.accept()).await.is_err(), "the proxy was asked");
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn under_tun_an_update_with_providers_counts_as_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/p", SERVER_A);
        let (nodes, clash) = with_provider(&e, &base, &pages, &format!("{base}/p")).await;
        assert!(!e.content_changed(&nodes, clash.as_ref()).await.unwrap().changed());
        // The same servers, but under TUN there is no telling.
        e.run.lock().await.as_mut().unwrap().tun_active = true;
        assert!(e.content_changed(&nodes, clash.as_ref()).await.unwrap().changed());
        // TUN was asked for and failed to start: the downloads go direct as without it.
        *e.tun_error.write().unwrap() = Some("TUN couldn't start".into());
        assert!(!e.content_changed(&nodes, clash.as_ref()).await.unwrap().changed());
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn under_tun_a_config_without_providers_is_still_compared() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let p = e.add_profile("proxies:\n  - {name: A, type: socks5, server: a.example, port: 1080}\nrules:\n  - MATCH,A\n", Some("clash".into())).await.unwrap();
        connected(&e).await;
        let (nodes, clash) = e.run.lock().await.as_mut().map(|r| {
            r.tun_active = true;
            (r.nodes.clone(), r.clash.clone())
        })
        .unwrap();
        assert!(clash.is_some() && !e.content_changed(&nodes, clash.as_ref()).await.unwrap().changed());
        e.paths.write_body(&p.id, "proxies:\n  - {name: A, type: socks5, server: a.example, port: 1080}\nrules:\n  - MATCH,DIRECT\n").unwrap();
        assert!(e.content_changed(&nodes, clash.as_ref()).await.unwrap().changed());
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn too_many_providers_to_compare_count_as_a_change() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/p", SERVER_A);
        let config = |n: usize| {
            let providers: String = (0..n).map(|i| format!("  P{i}: {{type: http, url: '{base}/p'}}\n")).collect();
            format!("proxy-providers:\n{providers}rules:\n  - MATCH,DIRECT\n")
        };
        set(&pages, "/sub", config(COMPARED_PROVIDERS));
        let p = e.add_profile(&format!("{base}/sub"), Some("many".into())).await.unwrap();
        connected(&e).await;
        let used = e.run.lock().await.as_ref().map(|r| (r.nodes.clone(), r.clash.clone())).unwrap();
        assert!(!e.content_changed(&used.0, used.1.as_ref()).await.unwrap().changed());
        e.paths.write_body(&p.id, &config(COMPARED_PROVIDERS + 1)).unwrap();
        e.stop().await.unwrap();
        connected(&e).await;
        let used = e.run.lock().await.as_ref().map(|r| (r.nodes.clone(), r.clash.clone())).unwrap();
        assert!(e.content_changed(&used.0, used.1.as_ref()).await.unwrap().changed(), "nothing changed, but it can't be told");
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn a_refused_providers_copy_stays_refused() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, _pages) = site().await;
        let body = format!("proxy-providers:\n  Gone: {{type: http, url: '{base}/gone'}}\nproxy-groups:\n  - {{name: Sel, type: select, use: [Gone]}}\n");
        let home = dir.path().join("home");
        std::fs::create_dir_all(home.join("providers")).unwrap();
        std::fs::write(home.join(kova_core::gen_mihomo::provider_file("Gone")), REFUSED_PROVIDER).unwrap();
        let (out, files) = e.localize_providers(&body, &home, ProviderRoute::Compare, Some(&format!("{base}/sub"))).await;
        assert_eq!(files.len(), 1);
        assert!(out.contains("REJECT"), "{out}");
    }

    /// A restart or a reconnect leaves the wait after a failed update as it is.
    #[tokio::test]
    async fn a_reconnect_does_not_end_the_wait_after_a_failed_update() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        quiet_settings(&e);
        e.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        connected(&e).await;
        let made = e.run.lock().await.take().unwrap();
        e.update_failures.lock().unwrap().insert("x".into(), (3, now()));
        // What `start_at` runs, with a launch that succeeds.
        let plan = super::Plan { front: CoreKind::Mihomo, bridged: Vec::new(), dropped: Vec::new(), shoes: Vec::new() };
        e.start_with(e.stop_epoch(), |_| async move { Ok((made, plan)) }).await.unwrap();
        assert!(e.status().running);
        assert_eq!(e.update_failures.lock().unwrap().len(), 1);
        // The user's own connect (here: already connected) does end it.
        e.start().await.unwrap();
        assert!(e.update_failures.lock().unwrap().is_empty());
        e.stop().await.unwrap();
    }

    #[tokio::test]
    async fn an_old_invalid_test_address_does_not_block_other_changes() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        e.settings.write().unwrap().core.test_url = "ftp://old".into();
        let mut s = e.settings();
        s.kill_switch = true;
        e.update_settings(s).await.unwrap();
        assert!(e.settings().kill_switch);
        let mut s = e.settings();
        s.core.test_url = "ftp://new".into();
        e.update_settings(s).await.unwrap_err();
        assert_eq!(e.settings().core.test_url, "ftp://old");
    }

    #[tokio::test]
    async fn a_restore_goes_on_when_the_routing_data_cannot_be_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let from = Engine::new(dir.path().join("from")).unwrap();
        let p = from.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        let mut settings = from.settings();
        settings.system_proxy = false;
        settings.core.geodata = unreachable_source();
        settings.active_profile = Some(p.id.clone());
        settings.favorites = vec![format!("{}/A", p.id)];
        settings.selections = HashMap::from([(format!("{}/Proxy", p.id), "A".to_string()), ("combined/Proxy".into(), "A".into())]);
        let backup = crate::backup::Backup { kova: "0".into(), created: 1, settings, profiles: vec![crate::backup::BackupProfile { body: from.paths.read_body(&p.id).unwrap(), profile: p }] };

        let e = Engine::new(dir.path().join("to")).unwrap();
        // A profile of its own is active here, so only the restore can switch.
        e.add_profile("trojan://pw@b.example:443#B", Some("mine".into())).await.unwrap();
        let mut events = e.subscribe();
        assert_eq!(e.import_backup(backup, true).await.unwrap(), (1, 0));
        let (s, added) = (e.settings(), e.profiles()[1].id.clone());
        assert_eq!(s.active_profile.as_ref(), Some(&added));
        assert_eq!(s.favorites, vec![format!("{added}/A")]);
        assert_eq!(s.selections.get(&format!("{added}/Proxy")).map(String::as_str), Some("A"));
        assert_eq!(s.selections["combined/Proxy"], "A");
        let mut told = false;
        while let Ok(event) = events.try_recv() {
            told |= matches!(event, super::Event::Notice { text } if text.contains("not all of it is in effect"));
        }
        assert!(told);
    }

    #[test]
    fn scratch_folders_left_behind_are_removed_at_start() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("runtime").join(".update.1.0.tmp");
        let kept = dir.path().join("runtime").join("main");
        std::fs::create_dir_all(left.join("providers")).unwrap();
        std::fs::create_dir_all(&kept).unwrap();
        std::fs::write(left.join("providers").join("kova-1.yaml"), SERVER_A).unwrap();
        Engine::new(dir.path()).unwrap();
        assert!(!left.exists() && kept.exists());
    }

    /// Changes made at the same time all stay, in memory and on disk.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn settings_changes_at_the_same_time_are_all_kept() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        quiet_settings(&e);
        let p = e.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        let star = format!("{}/A", p.id);
        let tasks: Vec<_> = (0..12)
            .map(|i| {
                let e = e.clone();
                tokio::spawn(async move { e.select(&format!("g{i}"), "A").await.unwrap() })
            })
            .collect();
        let mut s = e.settings();
        s.kill_switch = true;
        let (saved, starred) = tokio::join!(e.update_settings(s), e.set_favorites(vec![star.clone()]));
        saved.unwrap();
        starred.unwrap();
        for t in tasks {
            t.await.unwrap();
        }
        for s in [e.settings(), Engine::new(dir.path()).unwrap().settings()] {
            assert!(s.kill_switch);
            assert_eq!(s.favorites, vec![star.clone()]);
            assert_eq!(s.selections.len(), 12);
        }
    }

    #[test]
    fn the_wait_after_a_failed_update_doubles_up_to_a_limit() {
        let waits: Vec<i64> = (1..=7).map(|n| update_retry_delay(n, 12)).collect();
        assert_eq!(waits, [900, 1800, 3600, 7200, 14400, 21600, 21600]);
        assert_eq!(update_retry_delay(u32::MAX, 72), 21600);
        // Never longer than the profile's own interval.
        assert_eq!(update_retry_delay(9, 1), 3600);
    }

    #[test]
    fn backup_addresses_are_checked_as_http_requests() {
        let check = |backups: &[String]| super::subscription_addresses("https://sub.example/token", backups);
        for bad in ["", "ftp://e.test/", "http://e.test/", "https:/e.test", "https:///e.test", "https://e.test/a b", "https://SUB.example:443/token#other"] {
            assert!(check(&[bad.into()]).is_err());
        }
        let mut urls: Vec<_> = (0..3).map(|i| format!("https://e.test/{i}")).collect();
        assert!(check(&urls).is_ok());
        urls.push("https://e.test/3".into());
        assert!(check(&urls).is_err());
        assert!(check(&["https://e.test".into(), "https://E.TEST:443/#a".into()]).is_err());
        assert!(check(&[format!("https://e.test/{}", "a".repeat(8192))]).is_err());
        let addresses = check(&["https://SUB.example:443/other".into(), "https://sub.example:444/".into()]).unwrap();
        assert_eq!(addresses[0].origin(), addresses[1].origin());
        assert_ne!(addresses[0].origin(), addresses[2].origin());
    }

    #[test]
    fn backup_redirects_cannot_downgrade_https_or_outlive_an_edit() {
        let active = Arc::new(());
        let ticket = Arc::downgrade(&active);
        let allow = super::subscription_guard(&ticket);
        assert!(allow("http://sub.example/"));
        assert!(allow("https://sub.example/"));
        assert!(!allow("http://sub.example/redirect"));
        assert!(allow("https://mirror.example/redirect"));
        drop(active);
        assert!(!allow("https://mirror.example/redirect"));
    }

    #[tokio::test]
    async fn backup_addresses_are_ordered_and_failure_keeps_the_last_success() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        let primary = format!("{base}/primary");
        let first = "trojan://pw@a.example:443#First";
        let second = "#subscription-userinfo: upload=1; download=2; total=99\ntrojan://pw@b.example:443#Second";
        set(&pages, "/primary", first);
        let p = e.add_profile(&primary, None).await.unwrap();
        let backups = ["/blocked", "/second", "/third"].map(|path| format!("{base}{path}")).to_vec();
        let patch = super::ProfilePatch { backup_urls: Some(backups.clone()), ..Default::default() };
        let saved = e.edit_profile(&p.id, patch).await.unwrap();
        let invalid = super::ProfilePatch { name: Some("bad".into()), url: Some(backups[0].clone()), ..Default::default() };
        assert!(e.edit_profile(&p.id, invalid).await.is_err());
        assert_eq!(e.profiles()[0], saved);

        pages.lock().unwrap().clear(); // The primary now returns 404.
        set(&pages, "/blocked", "<html>blocked</html>");
        set(&pages, "/second", second);
        set(&pages, "/third", first);
        let updated = e.update_profile(&p.id).await.unwrap();
        assert_eq!(updated.source, saved.source);
        assert_eq!(e.profile_content(&p.id).unwrap(), second);
        assert_eq!(updated.usage.as_ref().unwrap().total, 99);

        set(&pages, "/second", "proxy-providers: {}");
        set(&pages, "/third", "");
        let error = e.update_profile(&p.id).await.unwrap_err().to_string();
        assert_eq!(error, "None of the subscription addresses returned a usable subscription");
        assert_eq!(e.profiles()[0], updated);
        assert_eq!(e.profile_content(&p.id).unwrap(), second);
        assert_eq!(e.update_failures.lock().unwrap()[&p.id].0, 1);

        set(&pages, "/primary", first);
        set(&pages, "/second", second);
        assert!(e.update_all().await.is_empty());
        assert_eq!(e.profile_content(&p.id).unwrap(), first);
        assert_eq!(e.profiles()[0].source, saved.source);
        let clear: super::ProfilePatch = serde_json::from_str(r#"{"backup_urls":[]}"#).unwrap();
        e.edit_profile(&p.id, clear).await.unwrap();
        pages.lock().unwrap().remove("/primary");
        let err = e.update_profile(&p.id).await.unwrap_err();
        assert!(matches!(err, crate::Error::Http(_)));
    }

    #[tokio::test]
    async fn invalid_backup_addresses_reject_the_whole_restore_before_writes() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        e.add_profile("trojan://pw@a.example:443#First", None).await.unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", "trojan://pw@b.example:443#Second");
        e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        let mut backup = crate::backup::read(&e.export_backup(None).unwrap(), None).unwrap();
        let restored = Engine::new(dir.path().join("restored")).unwrap();
        let before = std::fs::read(restored.paths.settings()).unwrap();
        for bad in [
            vec!["file:///invalid".into()],
            vec!["http://mirror.example/sub".into()],
            vec![format!("https://mirror.example/{}", "a".repeat(8192))],
            (0..4).map(|i| format!("https://mirror.example/{i}")).collect(),
        ] {
            let super::Source::Remote { url, backup_urls, .. } = &mut backup.profiles[1].profile.source else { unreachable!() };
            *url = "https://sub.example/sub".into();
            *backup_urls = bad;
            assert!(restored.import_backup(backup.clone(), true).await.is_err());
            assert!(restored.profiles().is_empty());
            assert!(!restored.paths.profiles_index().exists());
            assert_eq!(std::fs::read_dir(restored.paths.profiles_dir()).unwrap().count(), 0);
            assert_eq!(std::fs::read(restored.paths.settings()).unwrap(), before);
        }
    }

    #[tokio::test]
    async fn failed_index_save_does_not_activate_a_backup_address() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", "trojan://pw@a.example:443#A");
        let p = e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        e.update_failures.lock().unwrap().insert(p.id.clone(), (2, 1));
        std::fs::remove_file(e.paths.profiles_index()).unwrap();
        std::fs::create_dir(e.paths.profiles_index()).unwrap();
        let patch = super::ProfilePatch { backup_urls: Some(vec![format!("{base}/backup")]), ..Default::default() };
        assert!(e.edit_profile(&p.id, patch).await.is_err());
        assert_eq!(e.profiles()[0], p);
        assert_eq!(e.update_failures.lock().unwrap()[&p.id], (2, 1));
    }

    #[tokio::test]
    async fn combined_profiles_include_servers_but_no_clash_actions() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let profile = e.add_profile("proxies:\n  - {name: Direct out, type: direct}\n  - {name: D, type: DIRECT, server: fake.example}\n", None).await.unwrap();
        assert_eq!(e.profile_nodes(&profile.id).unwrap().len(), 2);
        assert!(e.combined_nodes().is_err());
        e.add_profile("trojan://pw@a.example:443#A", None).await.unwrap();
        let nodes = e.combined_nodes().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name, "A");
    }

    #[tokio::test]
    async fn single_address_keeps_servers_for_combined_even_if_xray_cannot_use_them() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", "trojan://pw@a.example:443#A");
        let p = e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        let patch = super::ProfilePatch { core: Some(super::CorePreference::Xray), ..Default::default() };
        e.edit_profile(&p.id, patch).await.unwrap();
        let body = "hysteria2://secret@203.0.113.87:443/#B";
        set(&pages, "/sub", body);
        e.update_profile(&p.id).await.unwrap();
        assert_eq!(e.profile_content(&p.id).unwrap(), body);
        assert_eq!(e.profile_nodes(super::COMBINED).unwrap()[0].name, "B");

        // With backups configured, keep searching for a usable Xray response.
        if super::effective_core(super::CorePreference::Xray) == super::CorePreference::Xray {
            set(&pages, "/alternative", "trojan://pw@c.example:443#C");
            let patch = super::ProfilePatch { backup_urls: Some(vec![format!("{base}/alternative")]), ..Default::default() };
            e.edit_profile(&p.id, patch).await.unwrap();
            e.update_profile(&p.id).await.unwrap();
            assert_eq!(e.profile_nodes(&p.id).unwrap()[0].name, "C");
        }
    }

    async fn backup_request(listener: &tokio::net::TcpListener) -> (tokio::net::TcpStream, String) {
        use tokio::io::AsyncReadExt;
        let (mut socket, _) = tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept()).await.unwrap().unwrap();
        let mut bytes = Vec::new();
        while !bytes.ends_with(b"\r\n\r\n") {
            assert_ne!(socket.read_buf(&mut bytes).await.unwrap(), 0);
        }
        (socket, String::from_utf8(bytes).unwrap().to_ascii_lowercase())
    }

    #[tokio::test]
    async fn backup_second_route_restarts_http_after_a_failed_https_upgrade() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let direct = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let tls = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/sub", direct.local_addr().unwrap());
        e.set_status(|s| {
            s.running = true;
            s.mixed_port = proxy.local_addr().unwrap().port();
        });
        let serve = async {
            let (mut socket, _) = backup_request(&direct).await;
            let redirect = format!("HTTP/1.1 302 Found\r\nLocation: https://{}/sub\r\nContent-Length: 0\r\n\r\n", tls.local_addr().unwrap());
            socket.write_all(redirect.as_bytes()).await.unwrap();
            drop(socket);
            drop(tokio::time::timeout(std::time::Duration::from_secs(5), tls.accept()).await.unwrap().unwrap());
            let (mut socket, request) = backup_request(&proxy).await;
            assert!(request.starts_with(&format!("get {address} ")));
            socket.write_all(b"HTTP/1.1 200 OK\r\n\r\ntrojan://pw@b.example:443#B").await.unwrap();
        };
        let active = Arc::new(());
        let ticket = Arc::downgrade(&active);
        let (result, ()) = tokio::join!(e.fetch_update_address(&address, false, &[], "", &ticket), serve);
        assert!(result.unwrap().body.ends_with("#B"));
    }

    #[tokio::test]
    async fn backup_credentials_stay_on_the_primary_origin_even_after_a_redirect() {
        use tokio::io::AsyncWriteExt;
        use tokio::net::TcpListener;

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", "trojan://pw@a.example:443#A");
        let p = e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        let home = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let away = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let primary = format!("http://{}", home.local_addr().unwrap());
        let other = format!("http://{}", away.local_addr().unwrap());
        let patch = super::ProfilePatch {
            url: Some(format!("{primary}/sub?private")),
            backup_urls: Some(vec![format!("{primary}/same"), format!("{other}/backup")]),
            headers: Some(vec![Header { name: "X-Token".into(), value: "private-token".into() }]),
            user_agent: Some("private-agent".into()),
            ..Default::default()
        };
        e.edit_profile(&p.id, patch).await.unwrap();
        let serve = async {
            for path in ["/sub?private", "/same", "/redirect", "/backup"] {
                let same = matches!(path, "/sub?private" | "/same");
                let (mut socket, request) = backup_request(if same { &home } else { &away }).await;
                assert!(request.starts_with(&format!("get {path} ")));
                for value in ["x-token: private-token", "user-agent: private-agent", "x-hwid: "] {
                    assert_eq!(request.contains(value), same);
                }
                let response = match path {
                    "/same" => format!("302 Found\r\nLocation: {other}/redirect\r\n\r\n"),
                    "/backup" => "200 OK\r\n\r\ntrojan://pw@b.example:443#B".into(),
                    _ => "403 Forbidden\r\n\r\n".into(),
                };
                socket.write_all(format!("HTTP/1.1 {response}").as_bytes()).await.unwrap();
            }
        };
        let (result, ()) = tokio::join!(e.update_profile(&p.id), serve);
        result.unwrap();
        assert_eq!(e.profile_nodes(&p.id).unwrap()[0].name, "B");
    }

    #[tokio::test]
    async fn delayed_backup_cannot_replace_an_edited_or_removed_profile() {
        use tokio::io::AsyncWriteExt;

        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        let body = "trojan://pw@a.example:443#A";
        set(&pages, "/sub", body);
        let p = e.add_profile(&format!("{base}/sub"), None).await.unwrap();
        pages.lock().unwrap().clear();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let backup = format!("http://{}/backup", listener.local_addr().unwrap());
        for remove in [false, true] {
            e.edit_profile(&p.id, super::ProfilePatch { backup_urls: Some(vec![backup.clone()]), ..Default::default() }).await.unwrap();
            let serve = async {
                let (mut socket, _) = backup_request(&listener).await;
                if remove {
                    e.remove_profile(&p.id).await.unwrap();
                } else {
                    e.edit_profile(&p.id, super::ProfilePatch { backup_urls: Some(vec![]), ..Default::default() }).await.unwrap();
                }
                socket.write_all(b"HTTP/1.1 200 OK\r\n\r\ntrojan://pw@b.example:443#B").await.unwrap();
            };
            let (result, ()) = tokio::join!(e.update_profile(&p.id), serve);
            assert!(result.is_err());
            assert!(e.update_failures.lock().unwrap().is_empty());
            if remove {
                assert!(e.profile_content(&p.id).is_err());
            } else {
                assert_eq!(e.profile_content(&p.id).unwrap(), body);
                assert_eq!(e.profiles()[0], p);
            }
        }
    }

    #[tokio::test]
    async fn a_failing_update_is_not_due_again_at_once() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let (base, pages) = site().await;
        set(&pages, "/sub", "trojan://pw@a.example:443#A\n");
        let p = e.add_profile(&format!("{base}/sub"), Some("sub".into())).await.unwrap();
        e.profiles.write().unwrap().get_mut(&p.id).unwrap().updated_at = 0;
        let due = |later: i64| e.profiles_due_at(now() + later).contains(&p.id);
        assert!(due(0));
        pages.lock().unwrap().clear();

        e.update_profile(&p.id).await.unwrap_err();
        assert!(!due(0) && due(901));
        e.update_profile(&p.id).await.unwrap_err();
        assert!(!due(901) && due(1801));
        // An edit may have fixed it.
        e.edit_profile(&p.id, super::ProfilePatch { name: Some("renamed".into()), ..Default::default() }).await.unwrap();
        assert!(due(0));
        // A success ends the waiting.
        e.update_profile(&p.id).await.unwrap_err();
        set(&pages, "/sub", "trojan://pw@a.example:443#A\n");
        e.update_profile(&p.id).await.unwrap();
        assert!(e.update_failures.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_refused_edit_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let p = e.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        let patch = super::ProfilePatch {
            name: Some("two".into()),
            core: Some(super::CorePreference::Xray),
            headers: Some(vec![Header { name: "bad name".into(), value: "x".into() }]),
            ..Default::default()
        };
        e.edit_profile(&p.id, patch).await.unwrap_err();
        let kept = &e.profiles()[0];
        assert_eq!((kept.name.as_str(), kept.core), ("one", p.core));
    }

    #[tokio::test]
    async fn settings_that_cannot_be_saved_do_not_replace_the_ones_in_use() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let before = e.settings();
        // A folder in the file's place: the save fails.
        std::fs::remove_file(e.paths.settings()).unwrap();
        std::fs::create_dir(e.paths.settings()).unwrap();
        let mut s = before.clone();
        s.core.mixed_port = 7999;
        e.update_settings(s).await.unwrap_err();
        assert_eq!(e.settings(), before);
    }

    /// An empty custom source fails to download without any network.
    pub(super) fn unreachable_source() -> GeoSource {
        GeoSource::Custom { geoip: String::new(), geosite: String::new() }
    }

    #[tokio::test]
    async fn a_failed_routing_data_download_does_not_leave_the_rest_unapplied() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let mut s = e.settings();
        s.core.geodata = unreachable_source();
        s.core.mixed_port = 7999;
        e.update_settings(s).await.expect_err("the download is reported");
        // The choice stays, and everything else about the change is in effect.
        assert_eq!(e.settings().core.geodata, unreachable_source());
        assert!(e.geodata_info().update_failed);
        assert_eq!(e.status().mixed_port, 7999);
        assert_eq!(Engine::new(dir.path()).unwrap().settings().core.mixed_port, 7999);
    }

    #[tokio::test]
    async fn a_failed_routing_data_download_keeps_the_connection() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        quiet_settings(&e);
        e.add_profile("trojan://pw@a.example:443#A", Some("one".into())).await.unwrap();
        let id = connected(&e).await;
        e.set_status(|s| s.running = true);
        let mut s = e.settings();
        s.core.geodata = unreachable_source();
        e.update_settings(s).await.expect_err("the download is reported");
        assert_eq!(e.run_id().await, Some(id), "a restart would change nothing");
        e.stop().await.unwrap();
    }
}

#[cfg(test)]
mod routing_data_tests {
    use kova_core::options::{GeoSource, Preset, Rule, RuleKind};

    use super::Engine;
    use super::update_tests::{Pages, set, site, unreachable_source};

    /// A geodata file (see `kova_core::geodata`) with the categories `names`.
    fn data(names: &[&str]) -> String {
        let mut file = Vec::new();
        for n in names {
            file.extend([0x0a, n.len() as u8 + 2, 0x0a, n.len() as u8]);
            file.extend(n.as_bytes());
        }
        String::from_utf8(file).unwrap()
    }

    const SITE: &[&str] = &["private", "category-ru", "category-ads-all"];
    const IP: &[&str] = &["private", "ru"];
    const BLOCKED_SITE: &[&str] = &["private", "category-ru", "category-ads-all", "ru-blocked"];
    const BLOCKED_IP: &[&str] = &["private", "ru", "ru-blocked"];

    /// A source of the user's own, served from this computer.
    fn served(pages: &Pages, base: &str, site_lists: &[&str], ip_lists: &[&str]) -> GeoSource {
        set(pages, "/geoip.dat", data(ip_lists));
        set(pages, "/geosite.dat", data(site_lists));
        GeoSource::Custom { geoip: format!("{base}/geoip.dat"), geosite: format!("{base}/geosite.dat") }
    }

    /// An engine with the default source's data in place.
    fn engine(dir: &std::path::Path) -> std::sync::Arc<Engine> {
        let e = Engine::new(dir).unwrap();
        e.change_settings(|s| {
            s.system_proxy = false;
            Ok(())
        })
        .unwrap();
        std::fs::write(e.paths.cores_dir().join("geoip.dat"), data(IP)).unwrap();
        std::fs::write(e.paths.cores_dir().join("geosite.dat"), data(SITE)).unwrap();
        e
    }

    fn installed_site(e: &Engine) -> String {
        std::fs::read_to_string(e.paths.cores_dir().join("geosite.dat")).unwrap()
    }

    async fn change(e: &Engine, f: impl FnOnce(&mut kova_core::options::RuntimeOptions)) -> crate::Result<()> {
        let mut s = e.settings();
        f(&mut s.core);
        e.update_settings(s).await
    }

    #[tokio::test]
    async fn a_preset_or_rule_the_data_has_no_list_for_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let before = e.settings();
        let refused = change(&e, |c| c.presets.push(Preset::ProxyBlockedRu)).await.unwrap_err().to_string();
        assert!(refused.starts_with("Nothing was changed.") && refused.contains("geosite:ru-blocked") && refused.contains("runetfreedom"), "{refused}");
        let refused = change(&e, |c| c.custom_rules.push(Rule::new(RuleKind::Geosite, "no-such-list", "REJECT"))).await.unwrap_err();
        assert!(refused.to_string().contains("geosite:no-such-list"), "{refused}");
        assert_eq!(e.settings(), before);
        assert_eq!(Engine::new(dir.path()).unwrap().settings(), before, "nothing was saved");
        // What the data has can be turned on, and other settings change as ever.
        change(&e, |c| c.presets = vec![Preset::DirectRu]).await.unwrap();
        change(&e, |c| c.custom_rules.push(Rule::new(RuleKind::Geoip, "RU", "DIRECT"))).await.unwrap();
        change(&e, |c| c.mixed_port = 7999).await.unwrap();
    }

    /// A rule switched off asks nothing of the routing data: one on a list the data lacks
    /// is kept, and refused only when it is switched on.
    #[tokio::test]
    async fn a_rule_switched_off_needs_no_routing_data() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let off = Rule { kind: RuleKind::Geosite, value: "no-such-list".into(), target: "REJECT".into(), disabled: true, server: None, note: None, group: None };
        change(&e, |c| c.custom_rules.push(off.clone())).await.unwrap();
        assert_eq!(e.settings().core.custom_rules, std::slice::from_ref(&off));
        assert!(e.check_geodata(&e.settings().core).await.is_ok());
        // Kept across a restart of Kova, still off.
        assert_eq!(Engine::new(dir.path()).unwrap().settings().core.custom_rules, [off]);
        let refused = change(&e, |c| c.custom_rules[0].disabled = false).await.unwrap_err();
        assert!(refused.to_string().contains("geosite:no-such-list"), "{refused}");
        assert!(e.settings().core.custom_rules[0].disabled, "nothing was changed");
        // A rule that can't be read is the same: kept while off, refused when switched on.
        change(&e, |c| c.custom_rules[0] = Rule { kind: RuleKind::IpCidr, value: "nonsense".into(), target: "DIRECT".into(), disabled: true, server: None, note: None, group: None }).await.unwrap();
        let refused = change(&e, |c| c.custom_rules[0].disabled = false).await.unwrap_err();
        assert!(refused.to_string().contains("can't be used"), "{refused}");
    }

    /// A new source whose download fails stays chosen, and the preset that needs it can't
    /// be turned on while its data isn't there, so no connect finds itself without it.
    #[tokio::test]
    async fn a_preset_waits_for_the_source_that_has_its_lists() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        change(&e, |c| c.geodata = unreachable_source()).await.expect_err("the download is reported");
        let refused = change(&e, |c| c.presets.push(Preset::ProxyBlockedRu)).await.unwrap_err().to_string();
        assert!(refused.starts_with("Nothing was changed.") && refused.contains("ru-blocked"), "{refused}");
        assert!(!e.settings().core.presets.contains(&Preset::ProxyBlockedRu));
        assert!(e.check_geodata(&e.settings().core).await.is_ok(), "a connect still has what it needs");

        // Chosen together with a source that can't be downloaded: nothing changes.
        let combined_dir = tempfile::tempdir().unwrap();
        let e = engine(combined_dir.path());
        let refused = change(&e, |c| {
            c.geodata = unreachable_source();
            c.presets.push(Preset::ProxyBlockedRu);
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(refused.contains("could not be downloaded"), "{refused}");
        assert_eq!(e.settings().core.geodata, GeoSource::Default);
    }

    #[test]
    fn a_save_that_waited_keeps_what_changed_meanwhile() {
        let before = crate::store::Settings::default();
        let mut new = before.clone();
        new.core.geodata = GeoSource::Runetfreedom;
        new.kill_switch = true;
        let mut now = before.clone();
        now.core.mixed_port = 7001;
        now.system_proxy = !now.system_proxy;
        let mut expected = now.clone();
        expected.core.geodata = GeoSource::Runetfreedom;
        expected.kill_switch = true;
        assert_eq!(super::rebased(&before, new, now), expected);
    }

    #[tokio::test]
    async fn a_source_without_a_list_in_use_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let e = engine(dir.path());
        let (base, pages) = site().await;
        let full = served(&pages, &base, BLOCKED_SITE, BLOCKED_IP);
        // The preset and the source that has its lists, at once.
        change(&e, |c| {
            c.geodata = full.clone();
            c.presets.push(Preset::ProxyBlockedRu);
        })
        .await
        .unwrap();
        assert!(installed_site(&e).contains("ru-blocked"));

        // Back to data without them while the preset is on: refused, nothing replaced.
        let refused = change(&e, |c| c.geodata = GeoSource::Custom { geoip: format!("{base}/other-ip"), geosite: format!("{base}/other-site") });
        set(&pages, "/other-ip", data(IP));
        set(&pages, "/other-site", data(SITE));
        let refused = refused.await.unwrap_err().to_string();
        assert!(refused.starts_with("Nothing was changed.") && refused.contains("geosite:ru-blocked"), "{refused}");
        assert_eq!(e.settings().core.geodata, full);
        assert!(installed_site(&e).contains("ru-blocked"));

        // The same source, which has lost the list: the data from before stays.
        served(&pages, &base, SITE, IP);
        let kept = e.refresh_geodata_files(true).await.unwrap_err().to_string();
        assert!(kept.contains("ru-blocked") && kept.contains("stays in use"), "{kept}");
        assert!(installed_site(&e).contains("ru-blocked"));

        // With the preset off at the same time, the other source is taken.
        change(&e, |c| {
            c.presets.retain(|p| *p != Preset::ProxyBlockedRu);
            c.geodata = GeoSource::Custom { geoip: format!("{base}/other-ip"), geosite: format!("{base}/other-site") };
        })
        .await
        .unwrap();
        assert!(!installed_site(&e).contains("ru-blocked"));
    }
}

#[cfg(test)]
mod suggestion_tests {
    use kova_core::options::{PROXY, Rule, RuleKind};
    use kova_core::smart::{Origin, Route, Suggestion};

    use super::Engine;

    #[tokio::test]
    async fn an_accepted_suggestion_goes_right_above_the_users_rule() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let rule = |kind, value: &str, target: &str| Rule::new(kind, value, target);
        let mut s = e.settings();
        s.system_proxy = false;
        s.core.custom_rules = vec![rule(RuleKind::DomainSuffix, "a.example", PROXY), rule(RuleKind::Geosite, "category-games", "DIRECT")];
        e.update_settings(s).await.unwrap();
        e.smart.suggest(Suggestion { domain: "modrinth.com".into(), route: Route::Proxy, reason: "reset".into(), rule: "GeoSite(category-games)".into(), origin: Origin::User, at: 0 });
        assert_eq!(e.smart_suggestions().len(), 1);

        e.accept_suggestion("modrinth.com").await.unwrap();
        let r = e.settings().core.custom_rules;
        let order: Vec<&str> = r.iter().map(|x| x.value.as_str()).collect();
        assert_eq!(order, ["a.example", "modrinth.com", "category-games"]);
        assert_eq!(r[1].target, PROXY);
        assert!(e.smart_suggestions().is_empty());

        // The user's rule is named as saved, however Mihomo spells it in its log.
        let mut s = e.settings();
        s.core.custom_rules.push(rule(RuleKind::IpCidr, "2001:0DB8::/32", "DIRECT"));
        e.update_settings(s).await.unwrap();
        e.smart.suggest(Suggestion { domain: "v6.example".into(), route: Route::Proxy, reason: "reset".into(), rule: "IPCIDR(2001:db8::/32)".into(), origin: Origin::User, at: 0 });
        let shown = serde_json::to_value(e.smart_suggestions()).unwrap();
        assert_eq!(shown[0]["rule"], "IPCIDR(2001:db8::/32)");
        assert_eq!(shown[0]["user_rule"], serde_json::json!({ "kind": "ip-cidr", "value": "2001:0DB8::/32", "target": "DIRECT" }));
        e.dismiss_suggestion("v6.example");

        // A dismissed site is not suggested again this session.
        e.smart.suggest(Suggestion { domain: "x.example".into(), route: Route::Proxy, reason: "reset".into(), rule: "GeoSite(category-ru)".into(), origin: Origin::Preset, at: 0 });
        e.dismiss_suggestion("x.example");
        assert!(e.smart_suggestions().is_empty());
    }

    /// A rule switched off took no connection, so no suggestion is about it, and an
    /// exception goes above the rule that is on.
    #[tokio::test]
    async fn a_rule_switched_off_is_not_the_one_a_suggestion_is_about() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        let rule = |value: &str, disabled| Rule { kind: RuleKind::DomainSuffix, value: value.into(), target: "DIRECT".into(), disabled, server: None, note: None, group: None };
        let mut s = e.settings();
        s.system_proxy = false;
        s.core.custom_rules = vec![rule("same.example", true), rule("other.example", false), rule("same.example", false)];
        e.update_settings(s).await.unwrap();
        let sg = |domain: &str| Suggestion { domain: domain.into(), route: Route::Proxy, reason: "reset".into(), rule: "DomainSuffix(same.example)".into(), origin: Origin::User, at: 0 };
        e.smart.suggest(sg("x.same.example"));
        let shown = e.smart_suggestions();
        assert_eq!(shown[0].user_rule, Some(rule("same.example", false)));
        e.accept_suggestion("x.same.example").await.unwrap();
        let rules = e.settings().core.custom_rules;
        let order: Vec<(&str, bool)> = rules.iter().map(|r| (r.value.as_str(), r.disabled)).collect();
        assert_eq!(order, [("same.example", true), ("other.example", false), ("x.same.example", false), ("same.example", false)]);
        // Only a rule that is on is the one that was meant.
        e.update_settings({ let mut s = e.settings(); s.core.custom_rules[3].disabled = true; s }).await.unwrap();
        e.smart.suggest(sg("y.same.example"));
        assert_eq!(e.smart_suggestions()[0].user_rule, None);
    }
}

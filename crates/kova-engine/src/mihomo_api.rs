//! Client for Mihomo's external controller (REST + streaming endpoints).

use std::collections::{HashMap, HashSet};
use std::net::IpAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::StreamExt;
use kova_core::gen_mihomo::RuleChanges;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::Error;

/// Provider server name → its provider, once known.
type Owners = std::sync::Arc<std::sync::Mutex<Option<std::sync::Arc<HashMap<String, String>>>>>;

#[derive(Clone)]
pub struct Mihomo {
    base: String,
    secret: String,
    http: reqwest::Client,
    stream_http: reqwest::Client,
    /// Which proxy provider each provider server belongs to (see `proxies`).
    owners: Owners,
    /// See `interruptions`; the clones count together.
    interruptions: std::sync::Arc<AtomicU64>,
}

fn seg(s: &str) -> String {
    percent_encode(s)
}

fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyGroup {
    pub name: String,
    /// `Selector`, `URLTest`, `Fallback`, `LoadBalance`, ...
    #[serde(rename = "type")]
    pub kind: String,
    pub now: String,
    pub all: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyInfo {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub udp: bool,
    pub alive: bool,
    /// Last measured delay in ms, `None` if never tested or failed.
    pub delay: Option<u32>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProxySnapshot {
    pub groups: Vec<ProxyGroup>,
    pub proxies: HashMap<String, ProxyInfo>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Traffic {
    pub up: u64,
    pub down: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Connection {
    pub id: String,
    pub host: String,
    pub dst: String,
    pub port: String,
    pub network: String,
    pub process: String,
    pub rule: String,
    pub chains: Vec<String>,
    pub upload: u64,
    pub download: u64,
    pub start: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ConnectionsSnapshot {
    pub upload_total: u64,
    pub download_total: u64,
    pub connections: Vec<Connection>,
}

pub(crate) struct HistorySnapshot {
    pub(crate) upload_total: u64,
    pub(crate) download_total: u64,
    pub(crate) connections: Option<HashMap<String, HistoryConnection>>,
}

pub(crate) struct HistoryConnection {
    pub(crate) start: String,
    pub(crate) process: String,
    pub(crate) upload: u64,
    pub(crate) download: u64,
}

/// Which open connections a change makes stale. Decided from `Connection::chains`: a plain
/// Direct rule gives just `DIRECT`; a proxied connection lists the server and every group on
/// the way (`PROXY`, `Auto`, `GLOBAL`, ...).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Closing<'a> {
    /// The server of this group was switched: connections through the group move. Others,
    /// Direct ones above all, are not affected and must not be cut.
    Via(&'a str),
    /// The mode became Direct: whatever still exits through a server or is rejected moves
    /// to the direct route, while connections that already exit direct stay, even through
    /// a selector set to DIRECT. The exit is the last element of the chains, like
    /// everywhere else (see smart routing).
    NotDirect,
    /// Servers were removed or changed under the running core: what exits through any
    /// server not in this set is closed, since it uses a definition that is gone.
    /// Connections that exit direct stay.
    Replaced(&'a HashSet<String>),
    /// These groups are gone or may choose otherwise: what goes through one of them is
    /// closed, also where it exits direct.
    Through(&'a HashSet<String>),
}

impl Closing<'_> {
    /// Whether a connection with these `chains` is to be closed. A connection without a
    /// known route is left alone: nothing says the change touches it.
    pub fn applies_to(&self, chains: &[String]) -> bool {
        match self {
            Closing::Via(group) => chains.iter().any(|c| c == group),
            Closing::NotDirect => chains.last().is_some_and(|exit| exit != "DIRECT"),
            Closing::Replaced(kept) => chains.last().is_some_and(|exit| exit != "DIRECT" && !kept.contains(exit)),
            Closing::Through(groups) => chains.iter().any(|c| groups.contains(c)),
        }
    }
}

/// A rule of the running core as its controller lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleLine {
    /// `DomainSuffix`, `ProcessName`, `Match`, ...
    pub kind: String,
    pub payload: String,
    /// A server or group, or the name of the list for a `SubRules` rule.
    pub target: String,
    /// How many connections it took since the config was loaded (`extra.hitCount`), when
    /// the core says.
    pub hits: Option<u64>,
}

/// An open connection as far as rules go.
#[derive(Debug, Clone, Default)]
pub struct Routed {
    /// The kind and value of the rule that chose its route; both empty when none did
    /// (Global and Direct mode, a port with a server of its own).
    pub rule: String,
    pub payload: String,
    /// Like [`Connection::chains`]: the rule's target first.
    pub chains: Vec<String>,
    /// The name rules are matched against, empty for a connection made to an address.
    pub host: String,
    pub ip: Option<IpAddr>,
    pub port: u16,
    pub network: String,
    /// File name of the program, empty when unknown.
    pub process: String,
}

impl Routed {
    /// From one entry of the controller's `/connections`.
    fn of(c: &Value) -> Self {
        let m = &c["metadata"];
        let st = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let sniffed = st(&m["sniffHost"]);
        Self {
            rule: st(&c["rule"]),
            payload: st(&c["rulePayload"]),
            chains: chains_of(c),
            host: if sniffed.is_empty() { st(&m["host"]) } else { sniffed },
            ip: st(&m["destinationIP"]).parse().ok(),
            port: st(&m["destinationPort"]).parse().unwrap_or(0),
            network: st(&m["network"]),
            process: st(&m["process"]),
        }
    }
}

/// Mihomo lists the chain from the exit node back to the group; this is the reverse.
fn chains_of(c: &Value) -> Vec<String> {
    c["chains"].as_array().map(|a| a.iter().rev().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

/// Which open connections new rules make stale: those the catch-all chose, those whose
/// rule is gone or sends them elsewhere now, and those a rule newly ahead of theirs
/// takes. A connection whose route the new rules leave alone stays.
#[derive(Debug)]
pub struct Rerouted<'a> {
    /// The rules before and after.
    pub before: &'a [RuleLine],
    pub after: &'a [RuleLine],
    pub changes: &'a RuleChanges,
}

impl Rerouted<'_> {
    pub fn applies_to(&self, c: &Routed) -> bool {
        if c.rule.is_empty() {
            return false;
        }
        if c.rule == "Match" || self.redefined(&c.rule, &c.payload) {
            return true;
        }
        let Some(chosen) = c.chains.first() else { return false };
        let same = |r: &RuleLine| r.kind == c.rule && r.payload == c.payload;
        // A `SubRules` rule's target is its list, not what the connection goes through.
        let sub = c.rule == "SubRules";
        let was = self.before.iter().position(|r| same(r) && (sub || r.target == *chosen));
        let target = match was {
            Some(j) => &self.before[j].target,
            None => chosen,
        };
        let Some(at) = self.after.iter().position(same) else { return true };
        if self.after[at].target != *target {
            return true;
        }
        // The first rule that matches wins, so only those now ahead of the connection's
        // own are looked at, in order. Those that were ahead before didn't match then and
        // don't now.
        let ahead = &self.before[..was.unwrap_or(0)];
        for r in &self.after[..at] {
            if ahead.iter().any(|o| o.kind == r.kind && o.payload == r.payload) && !self.redefined(&r.kind, &r.payload) {
                continue;
            }
            match self.matches(r, c) {
                Some(false) => {}
                Some(true) if r.target == "PASS" => {}
                Some(true) => return r.target != *target,
                // Can't be told from here: it may take the connection and send it another
                // way. (A `SubRules` rule's target is its list, so its way isn't known.)
                None if r.kind == "SubRules" || (r.target != "PASS" && r.target != *target) => return true,
                None => {}
            }
        }
        false
    }

    /// The rule reads the same and may now match other things.
    fn redefined(&self, kind: &str, payload: &str) -> bool {
        (kind == "SubRules" && self.changes.sub_rules) || (kind == "RuleSet" && self.changes.providers.contains(payload))
    }

    /// Whether `r` matches `c`, as Mihomo would; `None` when that takes more than what is
    /// known of the connection (the routing data, a rule list, a name lookup).
    fn matches(&self, r: &RuleLine, c: &Routed) -> Option<bool> {
        let value = r.payload.to_lowercase();
        let host = c.host.to_lowercase();
        // An address rule on a connection known by name alone looks the name up, unless
        // told not to.
        let unknown_ip = || if host.is_empty() || self.changes.no_resolve.contains(&value) { Some(false) } else { None };
        match r.kind.as_str() {
            "Match" => Some(true),
            "Domain" | "DomainSuffix" => matches_domain(&r.kind, &host, &value),
            "OR" => matches_domain_alias(&r.payload, &host),
            "DomainKeyword" => Some(!host.is_empty() && host.contains(&value)),
            "GeoSite" if host.is_empty() => Some(false),
            "ProcessName" => Some(c.process.to_lowercase() == value),
            "Network" => Some(c.network.to_lowercase() == value),
            "DstPort" => port_in(&value, c.port),
            "IPCIDR" => match c.ip {
                Some(ip) => in_cidr(&value, ip),
                None => unknown_ip(),
            },
            "GeoIP" => match c.ip {
                Some(ip) if value == "lan" => Some(is_lan(ip)),
                // No country has an address of a local network.
                Some(ip) if value.len() == 2 && is_lan(ip) => Some(false),
                Some(_) => None,
                None => unknown_ip(),
            },
            _ => None,
        }
    }
}

fn matches_domain(kind: &str, host: &str, value: &str) -> Option<bool> {
    match kind {
        "Domain" => Some(host == value),
        "DomainSuffix" => Some(host == value || host.strip_suffix(value).is_some_and(|h| h.ends_with('.'))),
        _ => None,
    }
}

/// Read the controller's two same-kind domain operands that Kova emits for IDNA.
/// Other logic remains indeterminate during a reload.
fn matches_domain_alias(payload: &str, host: &str) -> Option<bool> {
    let (left, right) = payload.strip_prefix("((")?.strip_suffix("))")?.split_once(") || (")?;
    let (kind, literal) = left.split_once(',')?;
    let (other_kind, ascii) = right.split_once(',')?;
    if kind != other_kind || !ascii.is_ascii() || [literal, ascii].into_iter().any(|value| {
        value.is_empty() || value.contains(['(', ')', ',']) || value.contains(char::is_whitespace)
    }) {
        return None;
    }
    Some(matches_domain(kind, host, literal)? || matches_domain(kind, host, ascii)?)
}

/// Mihomo's port list: `80`, `80/443`, `1000-2000`.
fn port_in(list: &str, port: u16) -> Option<bool> {
    let mut found = false;
    for part in list.split(['/', ',']) {
        let (from, to) = part.trim().split_once('-').unwrap_or((part.trim(), part.trim()));
        let (from, to): (u16, u16) = (from.parse().ok()?, to.parse().ok()?);
        found |= (from.min(to)..=from.max(to)).contains(&port);
    }
    Some(found)
}

fn in_cidr(cidr: &str, ip: IpAddr) -> Option<bool> {
    let (base, bits) = cidr.split_once('/')?;
    let (base, bits): (IpAddr, u32) = (base.parse().ok()?, bits.parse().ok()?);
    let same = |a: u128, b: u128, width: u32| (bits <= width).then(|| bits == 0 || (a ^ b) >> (width - bits) == 0);
    match (base, ip) {
        (IpAddr::V4(a), IpAddr::V4(b)) => same(u32::from(a).into(), u32::from(b).into(), 32),
        (IpAddr::V6(a), IpAddr::V6(b)) => same(a.into(), b.into(), 128),
        _ => Some(false),
    }
}

/// What Mihomo's `GEOIP,lan` matches.
fn is_lan(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(a) => a.is_private() || a.is_loopback() || a.is_unspecified() || a.is_link_local() || a.is_multicast(),
        IpAddr::V6(a) => a.is_loopback() || a.is_unspecified() || a.is_multicast() || a.is_unique_local() || a.is_unicast_link_local(),
    }
}

fn proxy_info(name: &str, p: &Value) -> ProxyInfo {
    let delay = p["history"].as_array().and_then(|h| h.last()).and_then(|h| h["delay"].as_u64()).filter(|d| *d > 0).map(|d| d as u32);
    ProxyInfo {
        name: name.to_string(),
        kind: p["type"].as_str().unwrap_or_default().to_string(),
        udp: p["udp"].as_bool().unwrap_or(false),
        alive: p["alive"].as_bool().unwrap_or(true),
        delay,
    }
}

/// The servers in Mihomo's `/providers/proxies` answer, as (provider, server). The
/// provider holding the profile's own servers (`Compatible`) is left out: `/proxies`
/// has those.
fn provider_servers_of(v: &Value) -> Vec<(String, Value)> {
    let Some(providers) = v["providers"].as_object() else { return Vec::new() };
    providers
        .iter()
        .filter(|(_, p)| p["vehicleType"].as_str() != Some("Compatible"))
        .flat_map(|(name, p)| p["proxies"].as_array().into_iter().flatten().map(move |s| (name.clone(), s.clone())))
        .collect()
}

impl Mihomo {
    pub fn new(port: u16, secret: &str) -> Self {
        let http = crate::fetch::builder().no_proxy().timeout(Duration::from_secs(15)).build().expect("client");
        let stream_http = crate::fetch::builder().no_proxy().build().expect("client");
        Self { base: format!("http://127.0.0.1:{port}"), secret: secret.to_string(), http, stream_http, owners: Default::default(), interruptions: Default::default() }
    }

    /// How often Kova has closed connections of this core, or given it a config, which
    /// closes some: what breaks off then says nothing about its other end.
    pub(crate) fn interruptions(&self) -> u64 {
        self.interruptions.load(Ordering::SeqCst)
    }

    /// Count one (see `interruptions`), before it is made.
    pub(crate) fn note_interruption(&self) {
        self.interruptions.fetch_add(1, Ordering::SeqCst);
    }

    fn req(&self, c: &reqwest::Client, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        c.request(method, format!("{}{path}", self.base)).bearer_auth(&self.secret)
    }

    async fn json(&self, path: &str) -> Result<Value, Error> {
        let r = self.req(&self.http, reqwest::Method::GET, path).send().await?;
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(Error::Core(v["message"].as_str().unwrap_or(status.as_str()).to_string()));
        }
        Ok(v)
    }

    pub async fn version(&self) -> Result<String, Error> {
        Ok(self.json("/version").await?["version"].as_str().unwrap_or_default().to_string())
    }

    /// Wait until the controller answers, or give up after `timeout`.
    pub async fn wait_ready(&self, timeout: Duration) -> bool {
        let deadline = tokio::time::Instant::now() + timeout;
        while tokio::time::Instant::now() < deadline {
            if self.version().await.is_ok() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(120)).await;
        }
        false
    }

    pub async fn proxies(&self) -> Result<ProxySnapshot, Error> {
        let v = self.json("/proxies").await?;
        let map = v["proxies"].as_object().cloned().unwrap_or_default();
        let mut snap = ProxySnapshot::default();
        for (name, p) in &map {
            snap.proxies.insert(name.clone(), proxy_info(name, p));
        }
        // Servers that come from a proxy provider are not in `/proxies`; they are listed
        // under the provider.
        let mut owners = HashMap::new();
        for (provider, p) in self.provider_servers().await {
            if let Some(name) = p["name"].as_str().filter(|n| !snap.proxies.contains_key(*n)) {
                snap.proxies.insert(name.to_string(), proxy_info(name, &p));
                owners.insert(name.to_string(), provider);
            }
        }
        *self.owners.lock().unwrap() = Some(std::sync::Arc::new(owners));
        // GLOBAL lists every group in config order; use it to order the groups.
        let order: Vec<String> = map.get("GLOBAL").and_then(|g| g["all"].as_array()).map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let to_group = |name: &str, p: &Value| -> Option<ProxyGroup> {
            let all = p["all"].as_array()?;
            Some(ProxyGroup {
                name: name.to_string(),
                kind: p["type"].as_str().unwrap_or_default().to_string(),
                now: p["now"].as_str().unwrap_or_default().to_string(),
                all: all.iter().filter_map(|x| x.as_str().map(String::from)).collect(),
            })
        };
        for name in order.iter().chain(std::iter::once(&"GLOBAL".to_string())) {
            if let Some(g) = map.get(name).and_then(|p| to_group(name, p)) {
                snap.groups.push(g);
            }
        }
        Ok(snap)
    }

    pub async fn select(&self, group: &str, name: &str) -> Result<(), Error> {
        let r = self.req(&self.http, reqwest::Method::PUT, &format!("/proxies/{}", seg(group))).json(&serde_json::json!({ "name": name })).send().await?;
        if r.status().is_success() { Ok(()) } else { Err(Error::Core(format!("could not select {name} in {group}"))) }
    }

    /// Every server of every proxy provider, with the provider's name. Mihomo keeps them
    /// out of `/proxies`.
    async fn provider_servers(&self) -> Vec<(String, Value)> {
        match self.json("/providers/proxies").await {
            Ok(v) => provider_servers_of(&v),
            Err(_) => Vec::new(),
        }
    }

    /// The URL that measures one server: servers of a proxy provider are found under it.
    async fn delay_path(&self, name: &str, url: &str, timeout_ms: u32) -> String {
        let cached = self.owners.lock().unwrap().clone();
        let owners = match cached {
            Some(o) => o,
            None => {
                let o: HashMap<String, String> = self.provider_servers().await.into_iter().filter_map(|(provider, p)| Some((p["name"].as_str()?.to_string(), provider))).collect();
                let o = std::sync::Arc::new(o);
                *self.owners.lock().unwrap() = Some(o.clone());
                o
            }
        };
        let query = format!("timeout={timeout_ms}&url={}", percent_encode(url));
        match owners.get(name) {
            Some(provider) => format!("/providers/proxies/{}/{}/healthcheck?{query}", seg(provider), seg(name)),
            None => format!("/proxies/{}/delay?{query}", seg(name)),
        }
    }

    /// Measure one proxy. `Ok(None)` means it timed out or failed.
    pub async fn delay(&self, name: &str, url: &str, timeout_ms: u32) -> Result<Option<u32>, Error> {
        let path = self.delay_path(name, url, timeout_ms).await;
        match self.json(&path).await {
            Ok(v) => Ok(v["delay"].as_u64().filter(|d| *d > 0).map(|d| d as u32)),
            Err(Error::Core(_)) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Why one proxy's latency test failed, in Mihomo's words, for the log.
    pub async fn delay_failure(&self, name: &str, url: &str, timeout_ms: u32) -> String {
        let path = self.delay_path(name, url, timeout_ms).await;
        match self.json(&path).await {
            Ok(_) => "it answered this time".to_string(),
            Err(e) => e.to_string(),
        }
    }

    /// Test every member of a group concurrently (done by Mihomo).
    pub async fn group_delay(&self, group: &str, url: &str, timeout_ms: u32) -> Result<HashMap<String, u32>, Error> {
        let path = format!("/group/{}/delay?timeout={timeout_ms}&url={}", seg(group), percent_encode(url));
        let v = self.json(&path).await.unwrap_or(Value::Null);
        Ok(v.as_object().map(|m| m.iter().filter_map(|(k, d)| d.as_u64().map(|d| (k.clone(), d as u32))).collect()).unwrap_or_default())
    }

    /// Resolve `name` the way Mihomo resolves for traffic: its addresses (fake ones in
    /// Fake-IP mode).
    pub async fn dns_query(&self, name: &str) -> Result<Vec<String>, Error> {
        let v = self.json(&format!("/dns/query?name={name}&type=A")).await?;
        Ok(v["Answer"].as_array().map(|a| a.iter().filter_map(|x| x["data"].as_str().map(str::to_string)).collect()).unwrap_or_default())
    }

    pub async fn connections(&self) -> Result<ConnectionsSnapshot, Error> {
        Ok(Self::connection_snapshot(&self.json("/connections").await?))
    }

    /// Aggregate counters remain usable when socket attribution is incomplete.
    pub(crate) async fn history_connections(&self) -> Result<HistorySnapshot, Error> {
        Self::history_snapshot(&self.json("/connections").await?)
    }

    pub(super) fn history_snapshot(v: &Value) -> Result<HistorySnapshot, Error> {
        let (Some(upload_total), Some(download_total)) =
            (v["uploadTotal"].as_u64(), v["downloadTotal"].as_u64())
        else {
            return Err(Error::Core("incomplete traffic history snapshot".into()));
        };
        Ok(HistorySnapshot {
            upload_total,
            download_total,
            connections: v.get("connections").and_then(Self::history_socket_list),
        })
    }

    fn history_socket_list(connections: &Value) -> Option<HashMap<String, HistoryConnection>> {
        const MAX_CONNECTIONS: usize = 8_192;
        const MAX_KEY_BYTES: usize = 128;
        if connections.is_null() {
            return Some(HashMap::new());
        }
        let open = connections.as_array()?;
        if open.len() > MAX_CONNECTIONS {
            return None;
        }

        let mut sockets = HashMap::with_capacity(open.len());
        for c in open {
            let id = c["id"].as_str().filter(|id| !id.is_empty() && id.len() <= MAX_KEY_BYTES)?;
            let start = match c.get("start") {
                None | Some(Value::Null) => "",
                Some(start) => start.as_str().filter(|start| start.len() <= MAX_KEY_BYTES)?,
            };
            let upload = c["upload"].as_u64()?;
            let download = c["download"].as_u64()?;
            let std::collections::hash_map::Entry::Vacant(entry) = sockets.entry(id.to_owned()) else {
                return None;
            };
            entry.insert(HistoryConnection {
                start: start.to_owned(),
                process: c["metadata"]["process"].as_str().unwrap_or_default().to_owned(),
                upload,
                download,
            });
        }
        Some(sockets)
    }

    fn connection_snapshot(v: &Value) -> ConnectionsSnapshot {
        ConnectionsSnapshot {
            upload_total: v["uploadTotal"].as_u64().unwrap_or(0),
            download_total: v["downloadTotal"].as_u64().unwrap_or(0),
            connections: v["connections"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|c| {
                    let m = &c["metadata"];
                    let st = |k: &str| m[k].as_str().unwrap_or_default().to_string();
                    let host = [st("host"), st("sniffHost")].into_iter().find(|h| !h.is_empty()).unwrap_or_else(|| st("destinationIP"));
                    let rule = match (c["rule"].as_str(), c["rulePayload"].as_str()) {
                        (Some(r), Some(p)) if !p.is_empty() => format!("{r} {p}"),
                        (Some(r), _) => r.to_string(),
                        _ => String::new(),
                    };
                    Connection {
                        id: c["id"].as_str().unwrap_or_default().to_string(),
                        host,
                        dst: st("destinationIP"),
                        port: st("destinationPort"),
                        network: st("network").to_uppercase(),
                        process: st("process"),
                        rule,
                        chains: chains_of(c),
                        upload: c["upload"].as_u64().unwrap_or(0),
                        download: c["download"].as_u64().unwrap_or(0),
                        start: c["start"].as_str().unwrap_or_default().to_string(),
                    }
                })
                .collect(),
        }
    }

    pub async fn close_connection(&self, id: &str) -> Result<(), Error> {
        self.note_interruption();
        self.close_own(id).await
    }

    /// Close a connection Kova made itself to ask about a route: nothing else breaks off
    /// with it, so it is not counted (see `interruptions`).
    pub(crate) async fn close_own(&self, id: &str) -> Result<(), Error> {
        let response = self.req(&self.http, reqwest::Method::DELETE, &format!("/connections/{}", seg(id))).send().await?;
        let status = response.status();
        // The socket may have closed on its own since it was listed.
        if status.is_success() || status == reqwest::StatusCode::NOT_FOUND {
            Ok(())
        } else {
            Err(Error::Core(format!("Mihomo could not close the connection: {status}")))
        }
    }

    /// The open connection made from port `source` of this computer: its id and chains
    /// (like [`Connection::chains`]).
    pub(crate) async fn connection_from(&self, source: u16) -> Result<Option<(String, Vec<String>)>, Error> {
        let v = self.json("/connections").await?;
        let port = source.to_string();
        let found = v["connections"].as_array().into_iter().flatten().find(|c| c["metadata"]["sourceIP"] == "127.0.0.1" && c["metadata"]["sourcePort"] == port.as_str());
        Ok(found.and_then(|c| Some((c["id"].as_str()?.to_string(), chains_of(c)))))
    }

    pub async fn close_all(&self) -> Result<(), Error> {
        self.note_interruption();
        self.req(&self.http, reqwest::Method::DELETE, "/connections").send().await?;
        Ok(())
    }

    /// Close the connections a server switch can change (those that go through `group`)
    /// and leave every other open, Direct ones included.
    pub async fn close_via(&self, group: &str) -> Result<(), Error> {
        self.close_where(Closing::Via(group)).await
    }

    /// Close every connection that does not go direct (see [`Closing::NotDirect`]).
    pub async fn close_not_direct(&self) -> Result<(), Error> {
        self.close_where(Closing::NotDirect).await
    }

    /// Close what a loaded config made stale: connections that exit through a server not
    /// in `kept` (see [`Closing::Replaced`]), those through a group in `groups` (see
    /// [`Closing::Through`]) and those the new rules route otherwise (see [`Rerouted`]).
    pub async fn close_stale(&self, kept: Option<&HashSet<String>>, groups: &HashSet<String>, rerouted: Option<&Rerouted<'_>>) -> Result<(), Error> {
        let v = self.json("/connections").await?;
        let ids = v["connections"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|c| {
                let r = Routed::of(c);
                kept.is_some_and(|k| Closing::Replaced(k).applies_to(&r.chains)) || Closing::Through(groups).applies_to(&r.chains) || rerouted.is_some_and(|x| x.applies_to(&r))
            })
            .filter_map(|c| c["id"].as_str().map(String::from))
            .collect();
        self.close_each(ids).await;
        Ok(())
    }

    /// The rules the core matches connections against, in order.
    pub async fn rules(&self) -> Result<Vec<RuleLine>, Error> {
        let v = self.json("/rules").await?;
        let st = |v: &Value| v.as_str().unwrap_or_default().to_string();
        let rules = v["rules"].as_array().ok_or_else(|| Error::Core("Mihomo did not list its rules".into()))?;
        Ok(rules.iter().map(|r| RuleLine { kind: st(&r["type"]), payload: st(&r["payload"]), target: st(&r["proxy"]), hits: r["extra"]["hitCount"].as_u64() }).collect())
    }

    pub(crate) async fn close_each(&self, ids: Vec<String>) {
        // A connection that ended meanwhile is no loss: ignore failures one by one.
        futures_util::stream::iter(ids).map(|id| async move { let _ = self.close_connection(&id).await; }).buffer_unordered(16).collect::<Vec<()>>().await;
    }

    /// Load `config` in place of the one the core runs, without restarting it: open
    /// connections stay. A config Mihomo can't read is refused and the old one stays.
    /// Not through the Kova service, whose gate refuses it (see `service::Request::Reload`).
    pub async fn reload(&self, config: &str) -> Result<(), Error> {
        let body = serde_json::json!({ "path": "", "payload": config });
        let r = self.req(&self.http, reqwest::Method::PUT, "/configs?force=true").timeout(Duration::from_secs(30)).json(&body).send().await?;
        if r.status().is_success() {
            return Ok(());
        }
        let status = r.status();
        let v: Value = r.json().await.unwrap_or(Value::Null);
        Err(Error::Core(format!("Mihomo did not take the new config: {}", v["message"].as_str().unwrap_or(status.as_str()))))
    }

    async fn close_where(&self, which: Closing<'_>) -> Result<(), Error> {
        let snapshot = match self.connections().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("could not list the connections to close ({which:?}): {e}");
                return Err(e);
            }
        };
        let ids: Vec<String> = snapshot.connections.into_iter().filter(|c| which.applies_to(&c.chains)).map(|c| c.id).collect();
        self.close_each(ids).await;
        Ok(())
    }

    /// Make Mihomo fetch a rule provider again.
    pub async fn update_rule_provider(&self, name: &str) -> Result<(), Error> {
        self.req(&self.http, reqwest::Method::PUT, &format!("/providers/rules/{}", seg(name))).send().await?.error_for_status()?;
        Ok(())
    }

    pub async fn set_mode(&self, mode: kova_core::options::Mode) -> Result<(), Error> {
        self.req(&self.http, reqwest::Method::PATCH, "/configs").json(&serde_json::json!({ "mode": mode })).send().await?.error_for_status()?;
        Ok(())
    }

    /// Stream newline-delimited JSON from `path`, calling `f` for each object, until the
    /// connection drops or `f` returns false.
    pub async fn stream(&self, path: &str, mut f: impl FnMut(Value) -> bool) -> Result<(), Error> {
        let r = self.req(&self.stream_http, reqwest::Method::GET, path).send().await?.error_for_status()?;
        let mut body = r.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = body.next().await {
            buf.extend_from_slice(&chunk?);
            while let Some(pos) = buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = buf.drain(..=pos).collect();
                if let Ok(v) = serde_json::from_slice::<Value>(&line)
                    && !f(v) {
                        return Ok(());
                    }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_snapshot_preserves_totals_with_incomplete_socket_lists() {
        use serde_json::json;

        let mut frame = json!({"uploadTotal": 17, "downloadTotal": 41});
        assert!(Mihomo::history_snapshot(&frame).unwrap().connections.is_none());

        let mut socket = json!({"id": "one", "upload": 2, "download": 3});
        for sockets in [Value::Null, json!([])] {
            frame["connections"] = sockets;
            assert!(Mihomo::history_snapshot(&frame).unwrap().connections.unwrap().is_empty());
        }
        for start in [None, Some(Value::Null), Some(json!("started"))] {
            let expected = start.as_ref().and_then(Value::as_str).unwrap_or_default();
            if let Some(value) = &start {
                socket["start"] = value.clone();
            }
            frame["connections"] = json!([socket.clone()]);
            let sockets = Mihomo::history_snapshot(&frame).unwrap().connections.unwrap();
            assert_eq!(sockets["one"].start.as_str(), expected);
        }

        let oversized = (0..8_193)
            .map(|id| json!({"id": id.to_string(), "upload": 2, "download": 3}))
            .collect::<Vec<_>>();
        for sockets in [
            json!({}),
            json!([null]),
            json!([socket.clone(), socket]),
            json!([{"id": "", "upload": 2, "download": 3}]),
            json!([{"id": "x".repeat(129), "upload": 2, "download": 3}]),
            json!([{"id": "one", "upload": 2, "download": 3, "start": "x".repeat(129)}]),
            json!([{"id": "one", "upload": 2, "download": 3, "start": 0}]),
            json!([{"id": "one", "upload": "2", "download": 3}]),
            json!([{"id": "one", "upload": 2}]),
            Value::Array(oversized),
        ] {
            frame["connections"] = sockets;
            let snapshot = Mihomo::history_snapshot(&frame).unwrap();
            assert_eq!((snapshot.upload_total, snapshot.download_total), (17, 41));
            assert!(snapshot.connections.is_none());
        }
    }

    #[test]
    fn history_snapshot_rejects_malformed_aggregate_counters() {
        use serde_json::json;

        for key in ["uploadTotal", "downloadTotal"] {
            let mut frame = json!({"uploadTotal": 17, "downloadTotal": 41, "connections": null});
            frame.as_object_mut().unwrap().remove(key);
            assert!(Mihomo::history_snapshot(&frame).is_err());
            for invalid in [Value::Null, json!("17"), json!(-1), json!(1.5)] {
                frame[key] = invalid;
                assert!(Mihomo::history_snapshot(&frame).is_err());
            }
        }
    }

    #[tokio::test]
    async fn closing_connections_accepts_gone_sockets_and_reports_rejections() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let api = Mihomo::new(listener.local_addr().unwrap().port(), "test-secret");
        let controller = tokio::spawn(async move {
            for (id, status) in [("open", "204 No Content"), ("gone", "404 Not Found"), ("denied", "403 Forbidden"), ("failed", "500 Internal Server Error")] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line, format!("DELETE /connections/{id} HTTP/1.1\r\n"));
                loop {
                    line.clear();
                    if stream.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let response = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                stream.get_mut().write_all(response.as_bytes()).await.unwrap();
            }
        });

        api.close_connection("open").await.unwrap();
        api.close_connection("gone").await.unwrap();
        for (id, status) in [("denied", "403 Forbidden"), ("failed", "500 Internal Server Error")] {
            assert!(matches!(api.close_connection(id).await, Err(Error::Core(message)) if message.ends_with(status)));
        }
        controller.await.unwrap();
    }

    #[test]
    fn provider_servers_are_listed_with_their_provider() {
        let v: Value = serde_json::json!({ "providers": {
            "default": { "vehicleType": "Compatible", "proxies": [{ "name": "direct", "type": "Direct" }] },
            "机场": { "vehicleType": "File", "proxies": [
                { "name": "HK 01", "type": "Trojan", "udp": true, "history": [{ "delay": 80 }] },
                { "name": "JP 01", "type": "Vless" } ] }
        }});
        let found = provider_servers_of(&v);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|(p, _)| p == "机场"));
        let info = proxy_info("HK 01", &found[0].1);
        assert_eq!((info.kind.as_str(), info.udp, info.delay), ("Trojan", true, Some(80)));
        assert!(provider_servers_of(&Value::Null).is_empty());
    }

    fn chain(c: &[&str]) -> Vec<String> {
        c.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_server_switch_closes_only_connections_through_that_group() {
        let via = Closing::Via("PROXY");
        // Group first, as `connections` lists it.
        assert!(via.applies_to(&chain(&["PROXY", "Auto", "HK 01"])));
        assert!(via.applies_to(&chain(&["GLOBAL", "PROXY", "HK 01"])));
        assert!(via.applies_to(&chain(&["PROXY"])));
        // A game routed Direct keeps its connection.
        assert!(!via.applies_to(&chain(&["DIRECT"])));
        // Another group, a similar name, rejected traffic, no route known.
        assert!(!via.applies_to(&chain(&["DE · fastest", "DE 01"])));
        assert!(!via.applies_to(&chain(&["PROXY2", "HK 01"])));
        assert!(!via.applies_to(&chain(&["proxy"])));
        assert!(!via.applies_to(&chain(&["REJECT"])));
        assert!(!via.applies_to(&chain(&["REJECT-DROP"])));
        assert!(!via.applies_to(&[]));
        // A selector that points at DIRECT is still the group being switched.
        assert!(via.applies_to(&chain(&["PROXY", "DIRECT"])));
    }

    #[test]
    fn a_changed_group_closes_what_goes_through_it_direct_or_not() {
        let changed = HashSet::from(["Games".to_string()]);
        let c = Closing::Through(&changed);
        assert!(c.applies_to(&chain(&["Games", "DIRECT"])));
        assert!(c.applies_to(&chain(&["PROXY", "Games", "HK 01"])));
        assert!(!c.applies_to(&chain(&["PROXY", "HK 01"])));
        assert!(!c.applies_to(&chain(&["DIRECT"])));
        assert!(!c.applies_to(&[]));
        assert!(!Closing::Through(&HashSet::new()).applies_to(&chain(&["Games", "DIRECT"])));
    }

    #[test]
    fn replaced_servers_close_only_what_exits_through_them() {
        let kept = HashSet::from(["HK 01".to_string()]);
        let r = Closing::Replaced(&kept);
        assert!(!r.applies_to(&chain(&["PROXY", "Auto", "HK 01"])));
        assert!(r.applies_to(&chain(&["PROXY", "Auto", "US 01"])));
        assert!(r.applies_to(&chain(&["US 01"])));
        // A game routed Direct keeps its connection, also through a group set to DIRECT.
        assert!(!r.applies_to(&chain(&["DIRECT"])));
        assert!(!r.applies_to(&chain(&["PROXY", "DIRECT"])));
        assert!(!r.applies_to(&[]));
    }

    fn rules(lines: &[&str]) -> Vec<RuleLine> {
        lines
            .iter()
            .map(|l| {
                let (kind, rest) = l.split_once(' ').unwrap();
                let (payload, target) = rest.rsplit_once(' ').unwrap_or(("", rest));
                RuleLine { kind: kind.into(), payload: payload.into(), target: target.into(), hits: None }
            })
            .collect()
    }

    fn routed(rule: &str, chains: &[&str]) -> Routed {
        let (rule, payload) = rule.split_once(' ').unwrap_or((rule, ""));
        Routed { rule: rule.into(), payload: payload.into(), chains: chain(chains), ..Default::default() }
    }

    fn stale(before: &[&str], after: &[&str], changes: &RuleChanges, c: &Routed) -> bool {
        let (before, after) = (rules(before), rules(after));
        Rerouted { before: &before, after: &after, changes }.applies_to(c)
    }

    #[test]
    fn new_rules_close_only_what_they_route_otherwise() {
        let none = RuleChanges::default();
        let old = ["ProcessName game.exe DIRECT", "DomainSuffix work.example PROXY", "Match DIRECT"];
        let game = Routed { process: "Game.exe".into(), ip: Some("203.0.113.7".parse().unwrap()), port: 27015, network: "udp".into(), ..routed("ProcessName game.exe", &["DIRECT"]) };
        let work = Routed { host: "a.work.example".into(), port: 443, network: "tcp".into(), process: "browser.exe".into(), ..routed("DomainSuffix work.example", &["PROXY", "HK 01"]) };
        let other = routed("Match", &["DIRECT"]);
        let check = |after: &[&str], c: &Routed| stale(&old, after, &none, c);

        // A new rule elsewhere: the catch-all's connections end, the others stay.
        let added = ["ProcessName game.exe DIRECT", "DomainSuffix blocked.example REJECT", "DomainSuffix work.example PROXY", "Match DIRECT"];
        assert!(check(&added, &other) && !check(&added, &game) && !check(&added, &work));
        // The rule is gone, or sends elsewhere.
        assert!(check(&["Match DIRECT"], &game));
        assert!(check(&["ProcessName game.exe REJECT", "Match DIRECT"], &game));
        assert!(check(&["ProcessName game.exe DIRECT", "DomainSuffix work.example DIRECT", "Match DIRECT"], &work));
        // No rule chose its route.
        assert!(!check(&["Match DIRECT"], &routed("", &["PROXY", "HK 01"])));

        // A rule now ahead that matches takes the connection, unless it sends it the same way.
        for ahead in ["ProcessName GAME.EXE PROXY", "IPCIDR 203.0.113.0/24 REJECT", "Network udp PROXY", "DstPort 27000-27100 PROXY", "Match REJECT"] {
            assert!(check(&[ahead, old[0], old[2]], &game), "{ahead}");
        }
        for ahead in ["ProcessName other.exe REJECT", "IPCIDR 198.51.100.0/24 REJECT", "DomainSuffix example.com REJECT", "GeoSite ads REJECT", "Network tcp REJECT", "DstPort 80/443 REJECT", "IPCIDR 203.0.113.0/24 DIRECT", "IPCIDR 203.0.113.0/24 PASS", "RuleSet list DIRECT", "RuleSet list PASS"] {
            assert!(!check(&[ahead, old[0], old[2]], &game), "{ahead}");
        }
        for ahead in ["Domain A.work.example REJECT", "DomainSuffix example REJECT", "DomainKeyword work DIRECT"] {
            assert!(check(&[ahead, old[1], old[2]], &work), "{ahead}");
        }
        assert!(!check(&["DomainSuffix ork.example REJECT", old[1], old[2]], &work), "a suffix ends at a dot");
        // What can't be told counts where it would send the connection another way,
        // whether or not that way blocks.
        for (ahead, ends) in [("GeoSite ads REJECT", true), ("GeoSite cn DIRECT", true), ("GeoIP xx Other", true), ("RuleSet list REJECT-DROP", true), ("RuleSet list PROXY", false), ("GeoSite ads PASS", false), ("SubRules (NETWORK,tcp) PROXY", true)] {
            assert_eq!(check(&[ahead, old[1], old[2]], &work), ends, "{ahead}");
        }
        // First match: behind the connection's own rule nothing can take it, so a game its
        // process rule sends direct stays whatever comes after that rule.
        let behind = [old[0], "RuleSet list PROXY", "GeoSite ads REJECT", old[1], old[2]];
        assert!(!check(&behind, &game));
        // Ahead of it, even what can't be told may take the game first.
        assert!(check(&["RuleSet list PROXY", old[0], old[2]], &game));
        // A rule ahead that surely matches decides before what stands behind it.
        assert!(!check(&["ProcessName game.exe DIRECT", "RuleSet list PROXY", old[2]], &game));
        assert!(!check(&["Network udp DIRECT", "RuleSet list PROXY", old[0], old[2]], &game));
        let alias = "OR ((DomainSuffix,пример.test) || (DomainSuffix,xn--e1afmkfd.test)) REJECT";
        let after = [alias, old[1], old[2]];
        assert!(!check(&after, &work), "an unrelated alias keeps the connection");
        for host in ["sub.пример.test", "sub.xn--e1afmkfd.test"] {
            let other = Routed { host: host.into(), ..other.clone() };
            assert!(check(&after, &other), "{host}");
        }
        assert_eq!(matches_domain_alias("((Domain,пример.test) || (ProcessName,test.exe))", "пример.test"), None);
        // A rule that was ahead before didn't match then, and doesn't count.
        let both = ["GeoSite ads REJECT", "DomainSuffix work.example PROXY", "Match DIRECT"];
        assert!(!stale(&both, &both[..2], &none, &work));
        // Moved ahead, it counts as new.
        assert!(stale(&[old[1], "GeoSite ads REJECT"], &both, &none, &work));
    }

    #[test]
    fn address_rules_and_lists_that_changed_are_told_apart() {
        let by_name = Routed { host: "a.work.example".into(), ..routed("DomainSuffix work.example", &["PROXY"]) };
        let old = ["DomainSuffix work.example PROXY"];
        let new = ["IPCIDR 10.0.0.0/8 REJECT", "DomainSuffix work.example PROXY"];
        // No address known: a rule that never looks names up can't match.
        assert!(stale(&old, &new, &RuleChanges::default(), &by_name));
        let no_resolve = RuleChanges { no_resolve: HashSet::from(["10.0.0.0/8".into()]), ..Default::default() };
        assert!(!stale(&old, &new, &no_resolve, &by_name));
        // No country has a local address.
        let local = Routed { ip: Some("192.168.1.2".parse().unwrap()), ..by_name.clone() };
        assert!(!stale(&old, &["GeoIP ru REJECT", old[0]], &RuleChanges::default(), &local));
        assert!(stale(&old, &["GeoIP lan REJECT", old[0]], &RuleChanges::default(), &local));

        // A rule list or sub-rules defined otherwise, under the same name.
        let listed = routed("RuleSet list", &["PROXY"]);
        let set = ["RuleSet list PROXY"];
        assert!(!stale(&set, &set, &RuleChanges::default(), &listed));
        assert!(stale(&set, &set, &RuleChanges { providers: HashSet::from(["list".into()]), ..Default::default() }, &listed));
        let sub = routed("SubRules (NETWORK,tcp)", &["DIRECT"]);
        let subs = ["SubRules (NETWORK,tcp) one"];
        assert!(!stale(&subs, &subs, &RuleChanges::default(), &sub));
        assert!(stale(&subs, &["SubRules (NETWORK,tcp) two"], &RuleChanges::default(), &sub));
        assert!(stale(&subs, &subs, &RuleChanges { sub_rules: true, ..Default::default() }, &sub));

        assert_eq!(in_cidr("::/0", "2001:db8::1".parse().unwrap()), Some(true));
        assert_eq!(in_cidr("2001:db8::/32", "2001:db9::1".parse().unwrap()), Some(false));
        assert_eq!(in_cidr("10.0.0.1/33", "10.0.0.1".parse().unwrap()), None);
        assert_eq!(port_in("80,443", 443), Some(true));
        assert_eq!(port_in("http", 80), None);
    }

    #[test]
    fn a_connection_is_read_as_mihomo_reports_it() {
        let c = serde_json::json!({ "rule": "DomainSuffix", "rulePayload": "work.example", "chains": ["HK 01", "PROXY"],
            "metadata": { "host": "10.0.0.1", "sniffHost": "a.work.example", "destinationIP": "10.0.0.1", "destinationPort": "443", "network": "tcp", "process": "a.exe" } });
        let r = Routed::of(&c);
        assert_eq!((r.rule.as_str(), r.payload.as_str(), r.chains), ("DomainSuffix", "work.example", chain(&["PROXY", "HK 01"])));
        assert_eq!((r.host.as_str(), r.ip, r.port, r.process.as_str()), ("a.work.example", Some("10.0.0.1".parse().unwrap()), 443, "a.exe"));
    }

    #[test]
    fn a_switch_to_direct_mode_closes_everything_that_does_not_go_direct() {
        let n = Closing::NotDirect;
        assert!(!n.applies_to(&chain(&["DIRECT"])));
        assert!(n.applies_to(&chain(&["PROXY", "Auto", "HK 01"])));
        assert!(n.applies_to(&chain(&["GLOBAL", "PROXY", "HK 01"])));
        assert!(n.applies_to(&chain(&["REJECT"])));
        assert!(n.applies_to(&chain(&["REJECT-DROP"])));
        // A selector set to DIRECT exits direct: it stays.
        assert!(!n.applies_to(&chain(&["PROXY", "DIRECT"])));
        assert!(!n.applies_to(&chain(&["Direct", "DIRECT"])));
        assert!(!n.applies_to(&chain(&["GLOBAL", "DIRECT"])));
        assert!(!n.applies_to(&[]));
    }
}

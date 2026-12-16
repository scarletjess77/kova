//! "Where does this go?": which rule of the running Mihomo takes an address, and where
//! its traffic goes. Nothing is matched here. Kova opens a connection to the address
//! through its own proxy port, reads in Mihomo's log which rule took exactly that
//! connection (told by the port it came from and the destination), and closes it without
//! sending anything. For a program there is nothing to open: the running rules are
//! searched for its name. Of the controller only what the Kova service's gate passes on
//! is asked for.

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use base64::Engine as _;
use kova_core::compat::CoreKind;
use kova_core::gen_mihomo::{self, Imported};
use kova_core::lookup::{Line, Owner, Owners, Query, Sent, authority, leads_to, names_program};
use kova_core::options::{Mode, Rule, RuntimeOptions};
use kova_core::smart::{self, Learned, PROVIDER_DIRECT, PROVIDER_DIRECT_IP, PROVIDER_PROXY, PROVIDER_PROXY_IP, Route, rule_key};
use serde::Serialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};

use super::{Engine, Front, Running};
use crate::mihomo_api::{Mihomo, ProxySnapshot, RuleLine};
use crate::{Error, Result};

/// How long Mihomo may take to say which rule took the connection.
const LIMIT: Duration = Duration::from_secs(11);
/// The pause for the log stream to be listening: Mihomo answers the request for it only
/// with its first line.
const SETTLE: Duration = Duration::from_millis(200);
/// With no line by then, a second connection is opened: the first may have been logged
/// before the stream listened. A connection that can't be opened is logged within
/// Mihomo's 5-second limit for it, which this is past.
const AGAIN: Duration = Duration::from_millis(6500);
/// How long a port stays one of Kova's questions: Mihomo goes on retrying a connection
/// it couldn't open for some seconds, and the Kova service's lines arrive late.
const REMEMBERED: Duration = Duration::from_secs(60);
/// How long after asking about an address Mihomo may log it under a name it looked that
/// address up for: it gives up on a connection it can't open after some seconds, and the
/// Kova service's lines arrive late. After that the port may be another connection's.
const RENAMED: Duration = Duration::from_secs(8);
/// How long the proxy port, which is this computer's, may take with a connection.
const ANSWER: Duration = Duration::from_secs(3);
/// How often a bare address is asked about on a port Mihomo sniffs. Each question counts
/// there as a connection whose site name couldn't be read, as nothing is sent, and after
/// six of those to one address and port Mihomo stops reading names from the connections
/// to it, other programs' too, so that their domain rules no longer take them. Four
/// leave room for theirs.
const SNIFFED_ASKS: u8 = 4;
/// Mihomo forgets those ten minutes after the last of them, which a question makes
/// moments after it is asked.
const SNIFFED_FORGOTTEN: Duration = Duration::from_secs(610);

/// How long Mihomo may take to list its rules for the hit counts, which are asked for again
/// every few seconds.
const HITS_LIMIT: Duration = Duration::from_secs(4);

/// The connections Kova opened to ask, so that Mihomo's lines about them stay out of the
/// log and smart routing neither learns from them nor acts on them.
#[derive(Default)]
pub(super) struct Asked(std::sync::Mutex<Vec<(Sent, Instant)>>);

impl Asked {
    fn add(&self, sent: Sent) {
        let mut list = self.0.lock().unwrap();
        list.retain(|(_, at)| at.elapsed() < REMEMBERED);
        list.push((sent, Instant::now()));
    }

    /// Whether a line of Mihomo's log is about a connection Kova opened to ask.
    pub(super) fn owns(&self, line: &str) -> bool {
        self.0.lock().unwrap().iter().any(|(sent, at)| {
            let age = at.elapsed();
            age < REMEMBERED && if age < RENAMED { sent.line(line) } else { sent.late_line(line) }.is_some()
        })
    }
}

/// What a look-up needs to know of the running core, kept with the connection.
#[derive(Default)]
pub(super) struct Known {
    /// Whose each rule of Mihomo's config is.
    owners: Owners,
    /// The user's own rules the config was made from, and where each stands in it
    /// (`None`: left out).
    custom: Vec<(Rule, Option<usize>)>,
    /// The routing mode the core is in, as Kova set it: the Kova service lets nobody
    /// read the controller's settings.
    pub(super) mode: Mode,
    /// The profile says itself what Mihomo sniffs, on ports of its choosing.
    own_sniffer: bool,
    /// See [`Sent::aliases`].
    aliases: Vec<String>,
    /// How often each bare address was asked about on a sniffed port, and when last.
    sniffed: HashMap<(IpAddr, u16), (u8, Instant)>,
}

impl Known {
    /// For a core running the config made with `opts`, from the imported profile `clash`
    /// when it is one.
    pub(super) fn of(opts: &RuntimeOptions, clash: Option<&str>) -> Self {
        let profile = clash.map(Imported::read);
        Self {
            owners: gen_mihomo::rule_owners(opts, profile.as_ref()),
            custom: opts.custom_rules.iter().cloned().zip(gen_mihomo::custom_rule_places(opts, profile.as_ref())).collect(),
            mode: opts.mode,
            own_sniffer: profile.as_ref().is_some_and(Imported::has_own_sniffer),
            aliases: profile.as_ref().map(Imported::host_aliases).unwrap_or_default(),
            sniffed: HashMap::new(),
        }
    }

    /// The same core after a change of its config: what was asked of it stays counted.
    pub(super) fn change(&mut self, to: Known) {
        let sniffed = std::mem::take(&mut self.sniffed);
        *self = Known { sniffed, ..to };
    }

    /// The core loaded a config, which starts Mihomo's count of failed sniffing over.
    pub(super) fn loaded(&mut self) {
        self.sniffed.clear();
    }

    /// Count a question about `host` on `port`, or say how long until it may be asked.
    fn count(&mut self, host: &str, port: u16) -> std::result::Result<(), Duration> {
        let Ok(ip) = host.parse::<IpAddr>() else { return Ok(()) };
        if !(self.own_sniffer || gen_mihomo::sniffs_port(port)) {
            return Ok(());
        }
        let (asks, last) = self.sniffed.entry((ip, port)).or_insert((0, Instant::now()));
        if last.elapsed() >= SNIFFED_FORGOTTEN {
            *asks = 0;
        }
        if *asks >= SNIFFED_ASKS {
            return Err(SNIFFED_FORGOTTEN.saturating_sub(last.elapsed()));
        }
        (*asks, *last) = (*asks + 1, Instant::now());
        Ok(())
    }
}

/// Whether the connection's own Mihomo has exited: its ports are for whoever takes them.
/// (The service looks at its own.)
fn ended(r: &mut Running) -> bool {
    match &mut r.front {
        Front::Local(p) => p.exited().is_some(),
        Front::Service(_) => false,
    }
}

/// Where traffic goes in the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum Way {
    Direct,
    Reject,
    Proxy,
}

/// The rule that takes an address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Taken {
    /// As Mihomo names it, such as `GeoSite(category-ru)` (see [`rule_key`]).
    pub rule: String,
    /// `None` when the running rules no longer list it.
    pub owner: Option<Owner>,
    /// For a rule of smart routing's learned lists: the entry that covers the address.
    pub learned: Option<Learned>,
}

/// The first running rule that names a program.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Naming {
    pub rule: String,
    pub owner: Owner,
    /// It has further conditions besides the program.
    pub conditional: bool,
    /// `None` for a rule that leads to a list of further rules.
    pub way: Option<Way>,
    /// The rule's target and what it leads through now.
    pub chain: Vec<String>,
}

/// The answer to "where does this go?".
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RouteAnswer {
    /// Not a domain, an IP address or a program's file name.
    Invalid,
    NotConnected,
    /// Xray is the core in front: it can't be asked which rule took a connection.
    Xray,
    /// Global or Direct mode: no rules are used.
    Mode { mode: Mode },
    /// Android: the core isn't told which program a connection is, so no rule on one
    /// matches.
    NoPrograms,
    /// Mihomo said nothing about the connection in time.
    Timeout { host: String, port: u16, seconds: u64 },
    /// A bare address was asked about too often to ask Mihomo again yet.
    TooOften { host: String, port: u16, minutes: u64 },
    Address {
        host: String,
        port: u16,
        /// The host is an address, not a name.
        ip: bool,
        /// `None`: no rule matches it.
        rule: Option<Taken>,
        way: Way,
        /// Where it was sent: the rule's target first, the server last.
        chain: Vec<String>,
        /// Why the destination couldn't be reached; the rule holds all the same.
        failure: Option<String>,
    },
    /// `rule` is `None` when no running rule names the program.
    Program { name: String, rule: Option<Naming> },
}

/// One of the user's own rules of the running config, and how many connections it took.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CountedRule {
    pub rule: Rule,
    /// Since the config was loaded; `None` for a rule the running config leaves out
    /// (switched off, say) or a core that doesn't count.
    pub hits: Option<u64>,
}

/// How often the user's own rules took a connection, or why that is not known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum RuleHits {
    NotConnected,
    /// Xray is the core in front: it counts nothing.
    Xray,
    /// Global or Direct mode: no rules are used.
    Mode { mode: Mode },
    /// None of the user's rules is in the running config (all are switched off, or a Clash
    /// profile isn't given them): there is nothing to count, and Mihomo is not asked.
    Unused,
    /// The user's rules as the running config was made from them, in order.
    Counts { rules: Vec<CountedRule> },
}

/// What came of opening a connection to ask.
enum Opening {
    Sent(TcpStream, Sent),
    /// The connection to the server is not up any more.
    Gone,
    /// See [`Known::count`].
    TooOften(Duration),
}

/// What came of asking.
enum Heard {
    /// Mihomo's line about the connection, and its chains while it was open.
    Line { sent: Sent, line: String, chains: Option<Vec<String>> },
    /// Mihomo said nothing in time.
    Nothing,
    Gone,
    TooOften(Duration),
}

/// Wait for the proxy port to take the request sent on `s`.
async fn taken(s: &mut TcpStream) -> Result<()> {
    let head = async {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && head.len() < 1024 && s.read(&mut byte).await? == 1 {
            head.push(byte[0]);
        }
        std::io::Result::Ok(head)
    };
    // Mihomo takes the request before it connects anywhere.
    match tokio::time::timeout(ANSWER, head).await {
        Ok(Ok(head)) if head.split(|b| *b == b' ').nth(1) == Some(b"200") => Ok(()),
        _ => Err(Error::Other("Kova's proxy port did not take the connection".into())),
    }
}

/// `target` and what each group on the way has chosen now.
fn follow(proxies: &ProxySnapshot, target: &str) -> Vec<String> {
    let mut chain = vec![target.to_string()];
    while let Some(g) = proxies.groups.iter().find(|g| Some(&g.name) == chain.last()) {
        if g.now.is_empty() || chain.contains(&g.now) {
            break;
        }
        chain.push(g.now.clone());
    }
    chain
}

/// The chain behind an `outbound` of the log (`target[server]`), when the connection
/// itself is no longer listed.
fn logged_chain(proxies: &ProxySnapshot, outbound: &str, target: Option<&str>) -> Vec<String> {
    let server = target.and_then(|t| Some((t, outbound.strip_prefix(t)?.strip_prefix('[')?.strip_suffix(']')?)));
    match server {
        Some((target, server)) => {
            let chain = follow(proxies, target);
            if chain.last().is_some_and(|last| last == server) { chain } else { vec![target.to_string(), server.to_string()] }
        }
        None => follow(proxies, target.filter(|t| *t == outbound).unwrap_or(outbound)),
    }
}

/// Where traffic through `chain` ends up, by what its last step is.
fn way_of(proxies: &ProxySnapshot, chain: &[String]) -> Way {
    let last = chain.last().map(String::as_str).unwrap_or_default();
    match proxies.proxies.get(last).map(|p| p.kind.as_str()) {
        Some("Direct") => Way::Direct,
        Some("Reject" | "RejectDrop") => Way::Reject,
        Some(_) => Way::Proxy,
        None if last == "DIRECT" => Way::Direct,
        None if last.starts_with("REJECT") => Way::Reject,
        None => Way::Proxy,
    }
}

impl Engine {
    /// Where does `input` go: a domain or IP address, with a port if wanted (443
    /// otherwise), or a program's file name. Only for an address does Kova open a
    /// connection to find out.
    pub async fn route_of(&self, input: &str) -> Result<RouteAnswer> {
        let Some(query) = Query::parse(input) else { return Ok(RouteAnswer::Invalid) };
        // One address at a time: each takes a connection, and some are counted.
        let _one = match query {
            Query::Address { .. } => Some(self.asking.lock().await),
            Query::Program(_) => None,
        };
        if !self.status().running {
            return Ok(RouteAnswer::NotConnected);
        }
        let (id, api, mode) = {
            let mut run = self.run.lock().await;
            let Some(r) = run.as_mut() else { return Ok(RouteAnswer::NotConnected) };
            if r.front_kind == CoreKind::Xray {
                return Ok(RouteAnswer::Xray);
            }
            if ended(r) {
                return Ok(RouteAnswer::NotConnected);
            }
            let Some(api) = r.api.clone() else { return Ok(RouteAnswer::NotConnected) };
            (r.id, api, r.known.mode)
        };
        if mode != Mode::Rule {
            return Ok(RouteAnswer::Mode { mode });
        }
        match query {
            Query::Address { host, port } => self.route_of_address(id, &api, host, port).await,
            Query::Program(_) if cfg!(target_os = "android") => Ok(RouteAnswer::NoPrograms),
            Query::Program(name) => self.route_of_program(id, &api, name).await,
        }
    }

    /// Open a connection to ask about `host`, through the proxy port of connection `id`.
    /// Nothing is sent to the destination, and Mihomo is at the connection while it is
    /// held. Looked at and sent under the `run` lock: a Mihomo that has ended leaves its
    /// port to whoever takes it, who would be given Kova's login (Android).
    async fn open_question(&self, id: u64, host: &str, port: u16) -> Result<Opening> {
        let (mut s, sent) = {
            let mut run = self.run.lock().await;
            let Some(r) = run.as_mut().filter(|r| r.id == id) else { return Ok(Opening::Gone) };
            if ended(r) {
                return Ok(Opening::Gone);
            }
            if let Err(wait) = r.known.count(host, port) {
                return Ok(Opening::TooOften(wait));
            }
            let socket = TcpSocket::new_v4()?;
            socket.bind(([127, 0, 0, 1], 0).into())?;
            let sent = Sent { source: socket.local_addr()?.port(), host: host.to_string(), port, aliases: r.known.aliases.clone() };
            // Noted before Mihomo can log it.
            self.asked.add(sent.clone());
            let to = authority(host, port);
            let mut request = format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\n");
            if let Some((user, password)) = self.proxy_login() {
                let login = base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}"));
                request.push_str(&format!("Proxy-Authorization: Basic {login}\r\n"));
            }
            request.push_str("\r\n");
            let proxy = ([127, 0, 0, 1], self.status().mixed_port).into();
            let send = async {
                let mut s = socket.connect(proxy).await?;
                s.write_all(request.as_bytes()).await?;
                std::io::Result::Ok(s)
            };
            let s = tokio::time::timeout(ANSWER, send).await.map_err(std::io::Error::from)??;
            (s, sent)
        };
        taken(&mut s).await?;
        Ok(Opening::Sent(s, sent))
    }

    /// Ask the Mihomo of connection `id`, behind `api`, which way a connection to `host`
    /// goes, waiting `limit` at most for it to say.
    async fn ask(&self, id: u64, api: &Mihomo, host: &str, port: u16, limit: Duration) -> Result<Heard> {
        let (tx, mut lines) = tokio::sync::mpsc::unbounded_channel();
        // The controller gives what is asked for, whatever log level the user chose.
        let log = api.stream("/logs?level=info", move |v| tx.send(v["payload"].as_str().unwrap_or_default().to_string()).is_ok());
        let hear = async {
            tokio::time::sleep(SETTLE).await;
            let mut open = match self.open_question(id, host, port).await? {
                Opening::Sent(s, sent) => vec![(s, sent)],
                Opening::Gone => return Ok(Heard::Gone),
                Opening::TooOften(wait) => return Ok(Heard::TooOften(wait)),
            };
            let again = tokio::time::sleep(AGAIN);
            tokio::pin!(again);
            let mut tried_again = false;
            let (answered, line) = loop {
                tokio::select! {
                    Some(line) = lines.recv() => {
                        if let Some(at) = open.iter().position(|(_, sent)| sent.line(&line).is_some()) {
                            break (at, line);
                        }
                    }
                    () = &mut again, if !tried_again => {
                        tried_again = true;
                        if let Opening::Sent(s, sent) = self.open_question(id, host, port).await? {
                            open.push((s, sent));
                        }
                    }
                    // The stream is over: the other arm below says so.
                    else => std::future::pending().await,
                }
            };
            // While they are still open here, the controller lists them with all their
            // chain. A rejected one may be gone already.
            let mut chains = None;
            if matches!(open[answered].1.line(&line), Some(Line::Opened(_))) {
                for (at, (_, sent)) in open.iter().enumerate() {
                    if let Ok(Some((connection, found))) = api.connection_from(sent.source).await {
                        if at == answered {
                            chains = Some(found);
                        }
                        let _ = api.close_own(&connection).await;
                    }
                }
            }
            Ok(Heard::Line { sent: open.swap_remove(answered).1, line, chains })
        };
        tokio::select! {
            heard = tokio::time::timeout(limit, hear) => heard.unwrap_or(Ok(Heard::Nothing)),
            ended = log => Err(ended.err().unwrap_or_else(|| Error::Core("Mihomo's log could not be read".into()))),
        }
    }

    /// The running rules of connection `id` with whose each is, or the answer there is
    /// instead when it ended or left Rule mode meanwhile. Read under the `run` lock, so
    /// that a reload doesn't change one and not the other.
    async fn running_rules(&self, id: u64, api: &Mihomo) -> Result<std::result::Result<(Vec<RuleLine>, Vec<Owner>), RouteAnswer>> {
        let mut run = self.run.lock().await;
        let Some(r) = run.as_mut().filter(|r| r.id == id) else { return Ok(Err(RouteAnswer::NotConnected)) };
        if ended(r) {
            return Ok(Err(RouteAnswer::NotConnected));
        }
        if r.known.mode != Mode::Rule {
            return Ok(Err(RouteAnswer::Mode { mode: r.known.mode }));
        }
        let rules = api.rules().await?;
        let owners = rules.iter().enumerate().map(|(i, line)| r.known.owners.of(i, rules.len(), &line.kind, &line.payload, &line.target)).collect();
        Ok(Ok((rules, owners)))
    }

    async fn route_of_address(&self, id: u64, api: &Mihomo, host: String, port: u16) -> Result<RouteAnswer> {
        let (sent, line, chains) = match self.ask(id, api, &host, port, LIMIT).await? {
            Heard::Line { sent, line, chains } => (sent, line, chains),
            Heard::Nothing => return Ok(RouteAnswer::Timeout { host, port, seconds: LIMIT.as_secs() }),
            Heard::Gone => return Ok(RouteAnswer::NotConnected),
            Heard::TooOften(wait) => return Ok(RouteAnswer::TooOften { host, port, minutes: wait.as_secs().div_ceil(60).max(1) }),
        };
        let (rules, owners) = match self.running_rules(id, api).await? {
            Ok(running) => running,
            Err(instead) => return Ok(instead),
        };
        let proxies = api.proxies().await?;
        let listed: Vec<(&str, &str, &str)> = rules.iter().map(|r| (r.kind.as_str(), r.payload.as_str(), r.target.as_str())).collect();
        let said = sent.line(&line).ok_or_else(|| Error::Core("Mihomo's log could not be read".into()))?.said(&listed);
        let target = said.at.map(|i| rules[i].target.as_str()).filter(|t| leads_to(&said.outbound, t));
        let chain = chains.filter(|c| !c.is_empty()).unwrap_or_else(|| logged_chain(&proxies, &said.outbound, target));
        let rule = said.rule.map(|rule| {
            let owner = said.at.and_then(|i| owners.get(i).copied());
            let learned = said.at.filter(|_| owner == Some(Owner::Learned)).and_then(|i| self.learned_entry(&rules[i].payload, &host));
            Taken { rule, owner, learned }
        });
        let way = way_of(&proxies, &chain);
        Ok(RouteAnswer::Address { ip: smart::parse_ip(&host).is_some(), host, port, rule, way, chain, failure: said.error })
    }

    /// The learned site in the list `provider` that covers `host`.
    fn learned_entry(&self, provider: &str, host: &str) -> Option<Learned> {
        let route = match provider {
            PROVIDER_PROXY | PROVIDER_PROXY_IP => Route::Proxy,
            PROVIDER_DIRECT | PROVIDER_DIRECT_IP => Route::Direct,
            _ => return None,
        };
        self.smart.list().into_iter().find(|l| l.route == route && smart::covers(&l.domain, host))
    }

    async fn route_of_program(&self, id: u64, api: &Mihomo, name: String) -> Result<RouteAnswer> {
        let (rules, owners) = match self.running_rules(id, api).await? {
            Ok(running) => running,
            Err(instead) => return Ok(instead),
        };
        // A rule that passes on decides nothing.
        let found = rules.iter().zip(owners).filter(|(r, _)| r.target != "PASS").find_map(|(r, owner)| names_program(&r.kind, &r.payload, &name).map(|conditional| (r, owner, conditional)));
        let rule = match found {
            Some((r, owner, conditional)) => {
                let proxies = api.proxies().await?;
                let chain = if r.kind == "SubRules" { Vec::new() } else { follow(&proxies, &r.target) };
                let way = (!chain.is_empty()).then(|| way_of(&proxies, &chain));
                Some(Naming { rule: rule_key(&r.kind, &r.payload), owner, conditional, way, chain })
            }
            None => None,
        };
        Ok(RouteAnswer::Program { name, rule })
    }
}

impl Engine {
    /// How many connections each of the user's own rules took since the connection was
    /// made or the config last changed, as the running Mihomo counts them. The `run` lock
    /// is let go before Mihomo is asked, so that a controller that doesn't answer can't
    /// hold up a disconnect or a reload; what was read is used only if the rules are still
    /// the ones it was read for.
    pub async fn rule_hits(&self) -> Result<RuleHits> {
        if !self.status().running {
            return Ok(RuleHits::NotConnected);
        }
        let (id, api, custom) = {
            let mut run = self.run.lock().await;
            let Some(r) = run.as_mut() else { return Ok(RuleHits::NotConnected) };
            if r.front_kind == CoreKind::Xray {
                return Ok(RuleHits::Xray);
            }
            if ended(r) {
                return Ok(RuleHits::NotConnected);
            }
            let Some(api) = r.api.clone() else { return Ok(RuleHits::NotConnected) };
            if r.known.mode != Mode::Rule {
                return Ok(RuleHits::Mode { mode: r.known.mode });
            }
            if r.known.custom.iter().all(|(_, place)| place.is_none()) {
                return Ok(RuleHits::Unused);
            }
            (r.id, api, r.known.custom.clone())
        };
        let running = tokio::time::timeout(HITS_LIMIT, api.rules()).await.map_err(|_| Error::Core("Mihomo did not list its rules in time".into()))??;
        // A reload meanwhile may have given the rules other places.
        if !self.run.lock().await.as_ref().is_some_and(|r| r.id == id && r.known.custom == custom) {
            return Err(Error::Core("the rules changed while their counts were read".into()));
        }
        let rules = custom
            .into_iter()
            .map(|(rule, place)| {
                // Check the running rule's kind, including the payload for an IDNA OR.
                let hits = place.and_then(|p| running.get(p)).filter(|line| rule.matches_mihomo_rule(&line.kind, &line.payload)).and_then(|line| line.hits);
                CountedRule { rule, hits }
            })
            .collect();
        Ok(RuleHits::Counts { rules })
    }
}

/// The gate the Kova service puts in front of its Mihomo, from the service's own source,
/// for the tests to hold a look-up's requests against.
#[cfg(test)]
#[path = "../../../kova-service/src/gate.rs"]
#[allow(dead_code)]
mod service_gate;

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
    use std::sync::{Arc, Mutex};

    use tokio::net::TcpListener;
    use tokio::sync::broadcast;

    use kova_core::options::RuleKind;

    use super::*;
    use crate::mihomo_api::{ProxyGroup, ProxyInfo};
    use crate::process::CoreProcess;

    /// A connected engine whose Mihomo is a stand-in: a controller behind the gate the
    /// Kova service puts in front of its own, and a proxy port that logs what it is told
    /// to about each connection.
    struct Fake {
        engine: Arc<Engine>,
        _dir: tempfile::TempDir,
        /// All that each connection to the proxy port sent.
        proxied: Arc<Mutex<Vec<Vec<u8>>>>,
        /// Each request to the controller, with the status the gate answered.
        requests: Arc<Mutex<Vec<(String, String)>>>,
        /// The most connections to the proxy port that were open at one time.
        most: Arc<AtomicUsize>,
    }

    impl Fake {
        async fn run_id(&self) -> u64 {
            self.engine.run.lock().await.as_ref().unwrap().id
        }

        fn connections(&self) -> usize {
            self.proxied.lock().unwrap().len()
        }

        async fn end(self) {
            let run = self.engine.run.lock().await.take();
            if let Some(run) = run {
                run.shutdown().await;
            }
        }
    }

    async fn head(s: &mut TcpStream) -> Vec<u8> {
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") && s.read(&mut byte).await.unwrap_or(0) == 1 {
            head.push(byte[0]);
        }
        head
    }

    async fn listen() -> (TcpListener, u16) {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        (l, port)
    }

    /// Mihomo's controller, as far as a look-up goes.
    async fn controller(lines: broadcast::Sender<String>, open: Arc<Mutex<Vec<u16>>>) -> u16 {
        let (l, port) = listen().await;
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                let (lines, open) = (lines.clone(), open.clone());
                tokio::spawn(async move {
                    let request = String::from_utf8_lossy(&head(&mut s).await).into_owned();
                    let mut words = request.split(' ');
                    let (method, path) = (words.next().unwrap_or_default(), words.next().unwrap_or_default());
                    if path.starts_with("/logs") {
                        let mut said = lines.subscribe();
                        let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n").await;
                        while let Ok(line) = said.recv().await {
                            let line = format!("{}\n", serde_json::json!({ "type": "info", "payload": line }));
                            if s.write_all(line.as_bytes()).await.is_err() {
                                return;
                            }
                        }
                        return;
                    }
                    let body = match (method, path) {
                        ("GET", "/rules") => serde_json::json!({ "rules": [
                            { "type": "Domain", "payload": "a.example", "proxy": "DIRECT", "extra": { "hitCount": 7, "missCount": 2 } },
                            { "type": "ProcessName", "payload": "steam.exe", "proxy": "DIRECT", "extra": { "hitCount": 0, "missCount": 9 } },
                            { "type": "Match", "payload": "", "proxy": "x --> y 127.0.0.1:1" },
                        ] }),
                        ("GET", "/proxies") => serde_json::json!({ "proxies": {} }),
                        ("GET", "/providers/proxies") => serde_json::json!({ "providers": {} }),
                        ("GET", "/connections") => {
                            let open: Vec<_> = open.lock().unwrap().iter().map(|p| serde_json::json!({ "id": format!("c{p}"), "chains": ["DIRECT"], "metadata": { "sourceIP": "127.0.0.1", "sourcePort": p.to_string() } })).collect();
                            serde_json::json!({ "connections": open })
                        }
                        _ => serde_json::json!({}),
                    }
                    .to_string();
                    let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                });
            }
        });
        port
    }

    /// The service's gate in front of `upstream`, and in front of that a note of each
    /// request and of what the gate answered it.
    async fn gated(upstream: u16, requests: Arc<Mutex<Vec<(String, String)>>>) -> u16 {
        let gate = service_gate::bind(0).await.unwrap();
        let gate_port = gate.local_addr().unwrap().port();
        let keys = service_gate::Keys { client_secret: "secret".into(), upstream_port: upstream, upstream_secret: "mihomos".into() };
        tokio::spawn(service_gate::serve(gate, Arc::new(keys)));
        let (l, port) = listen().await;
        tokio::spawn(async move {
            while let Ok((mut client, _)) = l.accept().await {
                let requests = requests.clone();
                tokio::spawn(async move {
                    let request = head(&mut client).await;
                    let mut gate = TcpStream::connect(("127.0.0.1", gate_port)).await.unwrap();
                    gate.write_all(&request).await.unwrap();
                    let mut answer = [0u8; 12];
                    if gate.read_exact(&mut answer).await.is_err() {
                        return;
                    }
                    let first = |bytes: &[u8]| String::from_utf8_lossy(bytes).lines().next().unwrap_or_default().to_string();
                    requests.lock().unwrap().push((first(&request), first(&answer)));
                    if client.write_all(&answer).await.is_ok() {
                        let _ = tokio::io::copy_bidirectional(&mut client, &mut gate).await;
                    }
                });
            }
        });
        port
    }

    /// [`Fake`]; `says` gives Mihomo's lines about the connection from a port to a
    /// destination. `core_ends`: the program standing in for Mihomo has exited.
    async fn fake(says: impl Fn(u16, &str) -> Vec<String> + Send + Sync + 'static, core_ends: bool) -> Fake {
        let (lines, _) = broadcast::channel(64);
        let open = Arc::new(Mutex::new(Vec::new()));
        let proxied = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let requests = Arc::new(Mutex::new(Vec::new()));
        let most = Arc::new(AtomicUsize::new(0));
        let api = gated(controller(lines.clone(), open.clone()).await, requests.clone()).await;
        let (l, proxy) = listen().await;
        let (seen, peak, says, now) = (proxied.clone(), most.clone(), Arc::new(says), Arc::new(AtomicUsize::new(0)));
        tokio::spawn(async move {
            while let Ok((mut s, from)) = l.accept().await {
                let (seen, peak, says, now, lines, open) = (seen.clone(), peak.clone(), says.clone(), now.clone(), lines.clone(), open.clone());
                tokio::spawn(async move {
                    peak.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                    let request = head(&mut s).await;
                    let to = String::from_utf8_lossy(&request).split(' ').nth(1).unwrap_or_default().to_string();
                    let at = {
                        let mut seen = seen.lock().unwrap();
                        seen.push(request);
                        seen.len() - 1
                    };
                    open.lock().unwrap().push(from.port());
                    let _ = s.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    for line in says(from.port(), &to) {
                        let _ = lines.send(line);
                    }
                    let mut more = Vec::new();
                    let _ = s.read_to_end(&mut more).await;
                    seen.lock().unwrap()[at].extend(more);
                    now.fetch_sub(1, SeqCst);
                });
            }
        });

        let dir = tempfile::tempdir().unwrap();
        let engine = Engine::new(dir.path()).unwrap();
        {
            let mut s = engine.settings.write().unwrap();
            s.system_proxy = false;
            s.core.mixed_port = proxy;
        }
        std::fs::create_dir_all(engine.paths.runtime_dir()).unwrap();
        #[cfg(windows)]
        let (program, args): (&str, &[&str]) = if core_ends { ("cmd.exe", &["/c", "exit"]) } else { ("PING.EXE", &["-n", "60", "127.0.0.1"]) };
        #[cfg(windows)]
        let program = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32").join(program);
        #[cfg(not(windows))]
        let (program, args): (_, &[&str]) = (std::path::PathBuf::from("/bin/sh"), if core_ends { &["-c", "exit"] } else { &["-c", "exec sleep 60"] });
        let mut core = CoreProcess::spawn("mihomo", &program, args, &engine.paths.runtime_dir(), &[], Arc::new(|_, _| {})).unwrap();
        if core_ends {
            for _ in 0..200 {
                if core.exited().is_some() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        assert_eq!(core.exited().is_some(), core_ends);
        let run = Running { id: super::super::next_run_id(), front: Front::Local(core), front_kind: CoreKind::Mihomo, sidecar: None, shoes: None, protected_programs: Vec::new(), tasks: Vec::new(), api: Some(Mihomo::new(api, "secret")), nodes: Vec::new(), clash: None, live: None, known: Default::default(), metrics_port: 0, main_group: "Proxy".into(), stall: None, tun_active: false, warning: None, probe: None, geodata: Default::default(), ended: false, unheard: false };
        *engine.run.lock().await = Some(run);
        engine.set_status(|s| {
            s.running = true;
            s.mixed_port = proxy;
        });
        Fake { engine, _dir: dir, proxied, requests, most }
    }

    /// The line of a connection a rule opened.
    fn opened(source: u16, to: &str) -> Vec<String> {
        vec![format!("[TCP] 127.0.0.1:{source}(kova) --> {to} match Domain(a.example) using DIRECT")]
    }

    /// Under the Kova service the controller is reached through its gate, which refuses
    /// what is not on its list: a look-up asks for nothing else, the mode included.
    #[tokio::test]
    async fn a_look_up_asks_nothing_the_service_gate_refuses() {
        let f = fake(opened, false).await;
        let answer = f.engine.route_of("a.example").await.unwrap();
        assert!(matches!(&answer, RouteAnswer::Address { rule: Some(t), way: Way::Direct, chain, .. } if t.rule == "Domain(a.example)" && chain.len() == 1), "{answer:?}");
        let answer = f.engine.route_of("steam.exe").await.unwrap();
        assert!(matches!(&answer, RouteAnswer::Program { rule: Some(_), .. }), "{answer:?}");
        let requests = f.requests.lock().unwrap().clone();
        for (request, status) in &requests {
            assert!(status.starts_with("HTTP/1.1 2"), "the gate refused {request}: {status}");
        }
        for asked in ["GET /logs?level=info ", "GET /connections ", "DELETE /connections/", "GET /rules ", "GET /proxies "] {
            assert!(requests.iter().any(|(r, _)| r.starts_with(asked)), "{asked} not in {requests:?}");
        }
        // The mode is Kova's own account.
        f.engine.run.lock().await.as_mut().unwrap().known.mode = Mode::Global;
        assert_eq!(f.engine.route_of("a.example").await.unwrap(), RouteAnswer::Mode { mode: Mode::Global });
        assert_eq!(f.requests.lock().unwrap().len(), requests.len());
        f.end().await;
    }

    /// The hit counts are read from the places the config gave the user's rules, with
    /// nothing asked of the controller that the service gate refuses.
    #[tokio::test]
    async fn the_hits_of_the_users_rules_are_read_from_their_places() {
        let f = fake(opened, false).await;
        let rule = |kind, value: &str, disabled| Rule { kind, value: value.into(), target: "DIRECT".into(), disabled, server: None, note: None, group: None };
        let hits = |answer: RuleHits| match answer {
            RuleHits::Counts { rules } => rules.into_iter().map(|r| r.hits).collect::<Vec<_>>(),
            other => panic!("{other:?}"),
        };
        let mut opts = RuntimeOptions { presets: Vec::new(), ..Default::default() };
        opts.custom_rules = vec![rule(RuleKind::Domain, "a.example", false), rule(RuleKind::ProcessName, "steam.exe", false)];
        f.engine.run.lock().await.as_mut().unwrap().known = Known::of(&opts, None);
        assert_eq!(hits(f.engine.rule_hits().await.unwrap()), [Some(7), Some(0)]);
        // One switched off has no place and no count.
        opts.custom_rules[1].disabled = true;
        f.engine.run.lock().await.as_mut().unwrap().known = Known::of(&opts, None);
        let answer = f.engine.rule_hits().await.unwrap();
        assert!(matches!(&answer, RuleHits::Counts { rules } if rules[1].rule.disabled && rules[1].hits.is_none()), "{answer:?}");
        assert_eq!(hits(answer), [Some(7), None]);
        // A place that is not the rule's kind is not counted for it.
        f.engine.run.lock().await.as_mut().unwrap().known.custom = vec![(rule(RuleKind::Geoip, "RU", false), Some(1))];
        assert_eq!(hits(f.engine.rule_hits().await.unwrap()), [None]);
        let requests = f.requests.lock().unwrap().clone();
        assert!(requests.iter().all(|(_, status)| status.starts_with("HTTP/1.1 2")) && requests.iter().any(|(r, _)| r.starts_with("GET /rules ")), "{requests:?}");

        // Without Mihomo in Rule mode there is nothing to say, and nothing is asked. Nor
        // when no rule of the user's is in the config: all switched off, or a Clash profile
        // that isn't given them.
        let asked = requests.len();
        opts.custom_rules[0].disabled = true;
        f.engine.run.lock().await.as_mut().unwrap().known = Known::of(&opts, None);
        assert_eq!(f.engine.rule_hits().await.unwrap(), RuleHits::Unused);
        opts.custom_rules[0].disabled = false;
        opts.apply_rules_to_clash_profiles = false;
        f.engine.run.lock().await.as_mut().unwrap().known = Known::of(&opts, Some("proxies: []\nrules:\n  - MATCH,DIRECT\n"));
        assert_eq!(f.engine.rule_hits().await.unwrap(), RuleHits::Unused);
        opts.apply_rules_to_clash_profiles = true;
        f.engine.run.lock().await.as_mut().unwrap().known = Known::of(&opts, Some("proxies: []\nrules:\n  - MATCH,DIRECT\n"));
        assert!(matches!(f.engine.rule_hits().await.unwrap(), RuleHits::Counts { .. }));
        let asked = asked + 1;
        f.engine.run.lock().await.as_mut().unwrap().known = Known::default();
        assert_eq!(f.engine.rule_hits().await.unwrap(), RuleHits::Unused, "no rules of the user's at all");
        assert_eq!(f.requests.lock().unwrap().len(), asked);
        f.engine.run.lock().await.as_mut().unwrap().known.mode = Mode::Direct;
        assert_eq!(f.engine.rule_hits().await.unwrap(), RuleHits::Mode { mode: Mode::Direct });
        f.engine.run.lock().await.as_mut().unwrap().known.mode = Mode::Rule;
        f.engine.run.lock().await.as_mut().unwrap().front_kind = CoreKind::Xray;
        assert_eq!(f.engine.rule_hits().await.unwrap(), RuleHits::Xray);
        assert_eq!(f.requests.lock().unwrap().len(), asked);
        f.engine.set_status(|s| s.running = false);
        assert_eq!(f.engine.rule_hits().await.unwrap(), RuleHits::NotConnected);
        f.end().await;
    }

    /// A controller that is slow to list its rules doesn't hold the `run` lock meanwhile (a
    /// disconnect or a reload takes it), and what it says after the rules have changed is
    /// not used for the new ones.
    #[tokio::test]
    async fn a_slow_controller_does_not_hold_up_the_run_lock() {
        let f = fake(opened, false).await;
        let (l, port) = listen().await;
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    head(&mut s).await;
                    tokio::time::sleep(Duration::from_millis(900)).await;
                    let body = serde_json::json!({ "rules": [{ "type": "Domain", "payload": "a.example", "proxy": "DIRECT", "extra": { "hitCount": 5 } }] }).to_string();
                    let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                });
            }
        });
        let mut opts = RuntimeOptions { presets: Vec::new(), ..Default::default() };
        opts.custom_rules = vec![Rule::new(RuleKind::Domain, "a.example", "DIRECT")];
        {
            let mut run = f.engine.run.lock().await;
            let r = run.as_mut().unwrap();
            r.known = Known::of(&opts, None);
            r.api = Some(Mihomo::new(port, "secret"));
        }
        // While Mihomo thinks, the lock is free.
        let asking = tokio::spawn({
            let engine = f.engine.clone();
            async move { engine.rule_hits().await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(tokio::time::timeout(Duration::from_millis(200), f.engine.run.lock()).await.is_ok(), "the run lock is held while Mihomo is asked");
        let answered = asking.await.unwrap().unwrap();
        assert!(matches!(&answered, RuleHits::Counts { rules } if rules[0].hits == Some(5)), "{answered:?}");
        // The rules change meanwhile (a reload): the answer is for the old ones.
        let asking = tokio::spawn({
            let engine = f.engine.clone();
            async move { engine.rule_hits().await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        opts.custom_rules[0].disabled = true;
        opts.custom_rules.push(Rule::new(RuleKind::Domain, "b.example", "DIRECT"));
        f.engine.run.lock().await.as_mut().unwrap().known.change(Known::of(&opts, None));
        assert!(asking.await.unwrap().is_err());
        f.end().await;
    }

    /// A Mihomo that has exited leaves its port to whoever takes it: nothing is asked.
    #[tokio::test]
    async fn no_hits_are_asked_of_a_mihomo_that_has_ended() {
        let f = fake(opened, true).await;
        assert_eq!(f.engine.rule_hits().await.unwrap(), RuleHits::NotConnected);
        assert!(f.requests.lock().unwrap().is_empty());
        f.end().await;
    }

    /// A line from the port is the connection's only if it goes where Kova asked to go,
    /// whatever a profile calls its groups.
    #[tokio::test]
    async fn another_destination_or_a_groups_name_does_not_answer_for_the_connection() {
        let f = fake(
            |source, to| {
                vec![
                    format!("[TCP] 127.0.0.1:{source}(kova) --> other.example:443 match Domain(a.example) using REJECT"),
                    format!("[TCP] dial 127.0.0.1:{source} --> {to} error: a (match Match/) 198.18.0.1:9 --> other.example:443 error: no"),
                    format!("[TCP] dial x --> y 127.0.0.1:1 (match Match/) 127.0.0.1:{source}(kova) --> {to} error: EOF"),
                ]
            },
            false,
        )
        .await;
        let answer = f.engine.route_of("b.example").await.unwrap();
        let RouteAnswer::Address { rule: Some(rule), chain, failure, .. } = &answer else { panic!("{answer:?}") };
        assert_eq!((rule.rule.as_str(), chain.join("|").as_str(), failure.as_deref()), ("Match", "x --> y 127.0.0.1:1", Some("EOF")));
        let source = f.engine.asked.0.lock().unwrap()[0].0.source;
        assert!(f.engine.asked.owns(&format!("[TCP] dial x --> y (match Match/) 127.0.0.1:{source} --> b.example:443 error: EOF")));
        assert!(!f.engine.asked.owns(&format!("[TCP] 127.0.0.1:{source}(chrome) --> other.example:443 match Match using DIRECT")));
        f.end().await;
    }

    /// A reused port must not hide another connection's line for as long as a question
    /// is remembered: soon only the destination asked counts.
    #[test]
    fn a_looked_up_name_counts_only_while_the_question_is_fresh() {
        let asked = Asked::default();
        asked.add(Sent { source: 5000, host: "203.0.113.7".into(), port: 443, aliases: vec!["real.example".into()] });
        let owns = |to: &str| asked.owns(&format!("[TCP] 127.0.0.1:5000(chrome) --> {to}:443 match Match using DIRECT"));
        assert!(owns("203.0.113.7") && owns("real.example") && owns("looked.up.example"));
        let Some(before) = Instant::now().checked_sub(RENAMED) else { return };
        asked.0.lock().unwrap()[0].1 = before;
        assert!(owns("203.0.113.7") && owns("real.example"));
        assert!(!owns("looked.up.example"));
    }

    /// A Mihomo that exited leaves its port to whoever takes it, who gets nothing.
    #[tokio::test]
    async fn nothing_is_sent_once_mihomo_has_ended() {
        let f = fake(opened, true).await;
        for input in ["a.example", "steam.exe"] {
            assert_eq!(f.engine.route_of(input).await.unwrap(), RouteAnswer::NotConnected, "{input}");
        }
        let id = f.run_id().await;
        assert!(matches!(f.engine.open_question(id, "a.example", 443).await.unwrap(), Opening::Gone));
        assert_eq!(f.connections(), 0);
        f.end().await;
    }

    /// Mihomo gives up reading site names from an address that sent it nothing too often.
    #[tokio::test]
    async fn a_bare_address_on_a_sniffed_port_is_asked_about_only_so_often() {
        let f = fake(opened, false).await;
        for _ in 0..SNIFFED_ASKS {
            assert!(matches!(f.engine.route_of("127.0.0.1").await.unwrap(), RouteAnswer::Address { .. }));
        }
        for same in ["127.0.0.1", "127.0.0.1:443", "::ffff:127.0.0.1"] {
            assert_eq!(f.engine.route_of(same).await.unwrap(), RouteAnswer::TooOften { host: "127.0.0.1".into(), port: 443, minutes: 11 }, "{same}");
        }
        assert_eq!(f.connections(), usize::from(SNIFFED_ASKS));
        // Another port, another address, a port that isn't sniffed, and a name.
        for other in ["127.0.0.1:80", "127.0.0.2", "127.0.0.1:5000", "a.example"] {
            let answer = f.engine.route_of(other).await.unwrap();
            assert!(matches!(answer, RouteAnswer::Address { .. }), "{other}: {answer:?}");
        }
        // A config the core loads starts its count over.
        f.engine.run.lock().await.as_mut().unwrap().known.loaded();
        assert!(matches!(f.engine.route_of("127.0.0.1").await.unwrap(), RouteAnswer::Address { .. }));

        // A profile with its own sniffer settings may sniff any port; ten minutes after
        // the last question the count is over.
        let mut known = Known { own_sniffer: true, ..Default::default() };
        for _ in 0..SNIFFED_ASKS {
            known.count("127.0.0.1", 5000).unwrap();
        }
        assert!(known.count("127.0.0.1", 5000).is_err());
        assert!(known.count("a.example", 5000).is_ok());
        if let Some(before) = Instant::now().checked_sub(SNIFFED_FORGOTTEN) {
            known.sniffed.values_mut().for_each(|(_, last)| *last = before);
            assert!(known.count("127.0.0.1", 5000).is_ok());
        }
        f.end().await;
    }

    #[tokio::test]
    async fn addresses_are_asked_about_one_at_a_time() {
        let f = fake(opened, false).await;
        let (a, b) = tokio::join!(f.engine.route_of("a.example"), f.engine.route_of("b.example"));
        assert!(matches!(a.unwrap(), RouteAnswer::Address { .. }) && matches!(b.unwrap(), RouteAnswer::Address { .. }));
        assert_eq!((f.connections(), f.most.load(SeqCst)), (2, 1));
        f.end().await;
    }

    /// A core that says nothing about the connection gets no answer made up for it. The
    /// request carries Kova's login where the port asks for it (Android), and nothing
    /// follows it: nothing is sent to the destination.
    #[tokio::test]
    async fn a_connection_mihomo_says_nothing_about_times_out() {
        let f = fake(|source, _| vec![format!("[TCP] 127.0.0.1:{source} --> other.example:443 match Match using DIRECT")], false).await;
        f.engine.set_tun_fd(Some(-1));
        f.engine.settings.write().unwrap().core.local_password = "pw".into();
        let (id, api) = (f.run_id().await, f.engine.mihomo().await.unwrap());
        let heard = f.engine.ask(id, &api, "::1", 5000, Duration::from_millis(800)).await.unwrap();
        assert!(matches!(heard, Heard::Nothing));
        tokio::time::sleep(Duration::from_millis(300)).await;
        let sent: Vec<String> = f.proxied.lock().unwrap().iter().map(|r| String::from_utf8_lossy(r).into_owned()).collect();
        assert_eq!(sent, ["CONNECT [::1]:5000 HTTP/1.1\r\nHost: [::1]:5000\r\nProxy-Authorization: Basic a292YTpwdw==\r\n\r\n"]);
        f.engine.set_tun_fd(None);
        f.end().await;
    }

    #[test]
    fn chains_and_ways_follow_the_groups() {
        let group = |name: &str, now: &str| ProxyGroup { name: name.into(), kind: "Selector".into(), now: now.into(), all: Vec::new() };
        let kind = |name: &str, kind: &str| (name.to_string(), ProxyInfo { name: name.into(), kind: kind.into(), udp: false, alive: true, delay: None });
        let proxies = ProxySnapshot {
            groups: vec![group("Proxy", "Auto"), group("Auto", "NL 1"), group("Ads", "REJECT"), group("Home", "Mine"), group("Loop", "Loop"), group("Spread", "")],
            proxies: [kind("NL 1", "Vless"), kind("REJECT", "Reject"), kind("Mine", "Direct"), kind("Spread", "LoadBalance")].into(),
        };
        let at = |target: &str| {
            let chain = follow(&proxies, target);
            (chain.join(" > "), way_of(&proxies, &chain))
        };
        assert_eq!(at("Proxy"), ("Proxy > Auto > NL 1".into(), Way::Proxy));
        assert_eq!(at("Ads"), ("Ads > REJECT".into(), Way::Reject));
        assert_eq!(at("Home"), ("Home > Mine".into(), Way::Direct));
        assert_eq!(at("Loop"), ("Loop".into(), Way::Proxy));
        assert_eq!(at("Spread"), ("Spread".into(), Way::Proxy));
        assert_eq!(at("DIRECT"), ("DIRECT".into(), Way::Direct));
        assert_eq!(at("REJECT-DROP"), ("REJECT-DROP".into(), Way::Reject));
        assert_eq!(logged_chain(&proxies, "Proxy[NL 1]", Some("Proxy")), ["Proxy", "Auto", "NL 1"]);
        assert_eq!(logged_chain(&proxies, "Proxy[NL 2]", Some("Proxy")), ["Proxy", "NL 2"]);
        assert_eq!(logged_chain(&proxies, "Ads", Some("Ads")), ["Ads", "REJECT"]);
    }

    #[tokio::test]
    async fn nothing_is_asked_without_a_connection_or_a_readable_question() {
        let dir = tempfile::tempdir().unwrap();
        let e = Engine::new(dir.path()).unwrap();
        assert_eq!(e.route_of("a b\r\n").await.unwrap(), RouteAnswer::Invalid);
        for input in ["example.org", "steam.exe"] {
            assert_eq!(e.route_of(input).await.unwrap(), RouteAnswer::NotConnected, "{input}");
        }
    }
}

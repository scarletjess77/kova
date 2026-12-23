//! Mihomo config generation.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};

use serde_json::{Value, json};
use serde_yaml_ng::{Mapping, Value as Yaml};

use crate::clash::to_clash;
use crate::compat::Plan;
use crate::lookup::{Owner, Owners};
use crate::model::Node;
use crate::options::*;
use crate::rule_target::{self, ServerTargets};

#[derive(Debug, thiserror::Error)]
pub enum GenError {
    #[error("the profile is not a valid YAML mapping: {0}")]
    Yaml(String),
}

const GEOX_BASE: &str = "https://github.com/MetaCubeX/meta-rules-dat/releases/download/latest";

fn geox_url(source: &GeoSource) -> Value {
    let (geoip, geosite) = source.urls();
    json!({
        "geoip": geoip,
        "geosite": geosite,
        "mmdb": format!("{GEOX_BASE}/country.mmdb"),
        "asn": format!("{GEOX_BASE}/GeoLite2-ASN.mmdb"),
    })
}

/// Settings every Mihomo config gets, whatever the profile says.
fn base(opts: &RuntimeOptions) -> Value {
    let mut v = json!({
        "mixed-port": opts.mixed_port,
        "allow-lan": opts.allow_lan,
        "bind-address": if opts.allow_lan { "*" } else { "127.0.0.1" },
        "mode": opts.mode,
        "log-level": opts.log_level,
        // With IPv6 off Mihomo gives TUN no IPv6 address, and IPv6 traffic then goes
        // around the VPN. In TUN mode it stays on; IPv6 off is then kept by DNS giving
        // no IPv6 answers (see `dns`).
        "ipv6": opts.ipv6 || opts.tun.enabled,
        "unified-delay": true,
        "tcp-concurrent": true,
        // Android doesn't let an app see other apps' connections.
        "find-process-mode": if opts.tun_fd.is_some() { "off" } else { "always" },
        "external-controller": format!("127.0.0.1:{}", opts.controller_port),
        "secret": opts.secret,
        "geodata-mode": true,
        // Phones and TV boxes: read the routing data from disk instead of holding all of
        // it (some 90 MB for the Russian lists) in memory.
        "geodata-loader": if opts.tun_fd.is_some() { "memconservative" } else { "standard" },
        // Never Mihomo's own download: its files are links to Kova's verified shared ones,
        // which the app (and the Kova service) refresh themselves.
        "geo-auto-update": false,
        "geo-update-interval": 24,
        "geox-url": geox_url(&opts.geodata),
        "profile": { "store-selected": true, "store-fake-ip": true },
    });
    // Android: every app on the phone can reach the proxy port, and through it learn the
    // server's address or skip the per-app VPN choice. Only Kova knows the login.
    // Desktop: other devices on the network need it once LAN sharing is on; programs on
    // this computer don't, as the system proxy can't send a login.
    if !opts.local_password.is_empty() && (opts.tun_fd.is_some() || opts.allow_lan) {
        v["authentication"] = json!([format!("{LOCAL_USER}:{}", opts.local_password)]);
        v["skip-auth-prefixes"] = if opts.tun_fd.is_some() { json!([]) } else { json!(["127.0.0.0/8", "::1/128"]) };
    }
    v
}

fn sniffer() -> Value {
    json!({
        "enable": true,
        "parse-pure-ip": true,
        "sniff": {
            "HTTP": { "ports": [80, "8080-8880"], "override-destination": true },
            "TLS": { "ports": [443, 8443] },
            "QUIC": { "ports": [443, 8443] },
        },
        "skip-domain": ["Mijia Cloud", "+.push.apple.com"],
    })
}

/// Whether Mihomo, with Kova's sniffer settings (see [`sniffer`]), waits for what a TCP
/// connection to a bare address on `port` sends, to read a site name from it.
pub fn sniffs_port(port: u16) -> bool {
    matches!(port, 80 | 443 | 8080..=8880)
}

/// An imported profile, read once for what looking up a route needs to know of it.
pub struct Imported(Yaml);

impl Imported {
    pub fn read(raw: &str) -> Self {
        Self(read_yaml(raw).unwrap_or(Yaml::Null))
    }

    /// It has sniffer settings of its own, which stay: on which ports Mihomo then sniffs
    /// is the profile's choice.
    pub fn has_own_sniffer(&self) -> bool {
        self.0.get("sniffer").is_some()
    }

    /// The names its `hosts` give in place of other names: Mihomo logs a connection
    /// under them.
    pub fn host_aliases(&self) -> Vec<String> {
        let hosts = self.0.get("hosts").and_then(Yaml::as_mapping).into_iter().flat_map(|m| m.values());
        hosts.filter_map(Yaml::as_str).filter(|to| to.parse::<IpAddr>().is_err() && crate::smart::is_dns_name(to)).map(String::from).collect()
    }

    /// Whether its own catch-all already goes direct or rejects, so that "only blocked
    /// sites" leaves it as it is.
    fn ends_without_a_server(&self) -> bool {
        let target = self.0.get("rules").and_then(Yaml::as_sequence).and_then(|r| r.iter().filter_map(Yaml::as_str).find(|r| is_match_rule(r))).and_then(match_target);
        target.is_some_and(|t| ["DIRECT", "REJECT", "REJECT-DROP"].contains(&t.as_str()))
    }
}

fn dns(opts: &RuntimeOptions) -> Value {
    let d = &opts.dns;
    let mut policy = serde_json::Map::new();
    let geosites: Vec<&str> = opts.presets.iter().flat_map(|p| p.direct_geosites().iter().copied()).collect();
    if !geosites.is_empty() && !opts.without_geodata {
        policy.insert(format!("geosite:{}", geosites.join(",")), json!(d.direct_nameservers));
    }
    let mut v = json!({
        "enable": true,
        "ipv6": opts.ipv6,
        "enhanced-mode": if d.fake_ip { "fake-ip" } else { "redir-host" },
        "fake-ip-range": "198.18.0.1/16",
        "fake-ip-filter": [
            "*.lan", "+.local", "+.localhost", "+.home.arpa",
            "+.msftconnecttest.com", "+.msftncsi.com", "time.*.com", "+.ntp.org", "+.pool.ntp.org",
            "+.stun.*.*", "+.stun.*.*.*", "localhost.ptlogin2.qq.com",
            "+.xboxlive.com", "+.nintendo.net", "+.playstation.net",
        ],
        "default-nameserver": ["1.1.1.1", "8.8.8.8", "77.88.8.8"],
        "nameserver": d.nameservers,
        "proxy-server-nameserver": d.direct_nameservers,
        "direct-nameserver": d.direct_nameservers,
    });
    // Mihomo makes up IPv6 answers in Fake-IP mode only with a range of its own.
    if opts.ipv6 {
        v["fake-ip-range6"] = json!("fdfe:dcba:9877::/64");
    }
    if !policy.is_empty() {
        v["nameserver-policy"] = Value::Object(policy);
    }
    v
}

fn tun(opts: &RuntimeOptions) -> Value {
    let t = &opts.tun;
    let mut v = json!({
        "enable": t.enabled,
        "stack": t.stack,
        "auto-route": t.auto_route,
        "auto-redirect": cfg!(target_os = "linux") && t.auto_route,
        "auto-detect-interface": true,
        "strict-route": t.strict_route,
        "dns-hijack": ["any:53", "tcp://any:53"],
        "mtu": t.mtu,
    });
    if !opts.tun_exclude.is_empty() {
        v["route-exclude-address"] = json!(opts.tun_exclude);
    }
    if let Some(fd) = opts.tun_fd {
        // Android: the system made the interface and set its routes and DNS; Kova's own
        // traffic (the core included) is kept out of it by the VPN itself.
        v["file-descriptor"] = json!(fd);
        v["stack"] = json!("gvisor");
        for k in ["auto-route", "auto-redirect", "auto-detect-interface", "strict-route"] {
            v[k] = json!(false);
        }
    }
    v
}

/// Rules that must come before everything else: traffic of processes that are part of
/// Kova itself goes direct. In TUN mode the Xray bridge's connections to its servers are
/// captured too, and without this they would be routed back into the bridge.
fn bypass_rules(opts: &RuntimeOptions) -> Vec<String> {
    opts.bypass_processes.iter().map(|p| format!("PROCESS-NAME,{p},DIRECT")).collect()
}

/// For the "only blocked sites" preset, the catch-all must be DIRECT whatever the
/// profile's own rules say.
fn blocked_only(opts: &RuntimeOptions) -> bool {
    opts.presets.contains(&Preset::ProxyBlockedRu)
}

/// Smart routing's rule lists and probe ports, added to the config when it is on.
/// Learned sites come right after the user's rules and presets: they were learned
/// from traffic that only the catch-all matched, so they never override a rule.
fn apply_smart(doc: &mut Mapping, opts: &RuntimeOptions, main: &str) -> Vec<String> {
    use crate::smart::{PROVIDER_DIRECT, PROVIDER_DIRECT_IP, PROVIDER_PROXY, PROVIDER_PROXY_IP, PROVIDERS};
    let Some(sm) = &opts.smart else { return Vec::new() };
    let to_yaml = |v: Value| serde_yaml_ng::to_value(v).expect("json to yaml");
    let provider = |name: &str| {
        // Fetched from Kova over loopback and refreshed through the controller whenever
        // a site is learned; `interval: 0` keeps Mihomo from polling on its own.
        let behavior = if name.ends_with("-ip") { "ipcidr" } else { "domain" };
        to_yaml(json!({ "type": "http", "behavior": behavior, "format": "text", "url": format!("{}{name}.txt", sm.lists_url), "path": format!("./{name}.txt"), "interval": 0 }))
    };
    let mut providers = match doc.remove("rule-providers") {
        Some(Yaml::Mapping(m)) => m,
        _ => Mapping::new(),
    };
    for name in PROVIDERS {
        providers.insert(Yaml::String(name.into()), provider(name));
    }
    doc.insert(Yaml::String("rule-providers".into()), Yaml::Mapping(providers));

    let mut listeners = match doc.remove("listeners") {
        Some(Yaml::Sequence(s)) => s,
        _ => Vec::new(),
    };
    for (name, port, proxy) in [("kova-probe-direct", sm.direct_port, "DIRECT"), ("kova-probe-proxy", sm.proxy_port, main)] {
        let mut l = json!({ "name": name, "type": "mixed", "listen": "127.0.0.1", "port": port, "udp": false, "proxy": proxy });
        // Only Kova's checks use these; without a login any local program could.
        if !sm.password.is_empty() {
            l["users"] = json!([{ "username": LOCAL_USER, "password": sm.password }]);
        }
        listeners.push(to_yaml(l));
    }
    doc.insert(Yaml::String("listeners".into()), Yaml::Sequence(listeners));
    vec![
        format!("RULE-SET,{PROVIDER_DIRECT},DIRECT"),
        format!("RULE-SET,{PROVIDER_PROXY},{main}"),
        // Addresses only match connections that are already to an address: a name is
        // never resolved just to check these.
        format!("RULE-SET,{PROVIDER_DIRECT_IP},DIRECT,no-resolve"),
        format!("RULE-SET,{PROVIDER_PROXY_IP},{main},no-resolve"),
    ]
}

/// Mihomo refuses duplicate listener names. Keep the profile's names intact.
fn add_listener(doc: &mut Mapping, base: &str, make: impl FnOnce(&str) -> Value) {
    if matches!(doc.get("listeners"), None | Some(Yaml::Null)) {
        doc.insert("listeners".into(), Yaml::Sequence(Vec::new()));
    }
    // Leave a malformed list for Mihomo to refuse as before.
    let Some(Yaml::Sequence(listeners)) = doc.get_mut("listeners") else { return };
    let taken: HashSet<_> = listeners.iter().filter_map(|l| l.get("name")?.as_str()).collect();
    let mut name = base.to_string();
    let mut n = 1;
    while taken.contains(name.as_str()) {
        n += 1;
        name = format!("{base}-{n}");
    }
    listeners.push(serde_yaml_ng::to_value(make(&name)).expect("json to yaml"));
}

/// Pin transfer checks to their selectors even when the profile's rules go direct.
/// A missing proxy would let Mihomo route the check like ordinary traffic.
fn apply_stall_listener(doc: &mut Mapping, opts: &RuntimeOptions, main: &str) {
    let Some(port) = opts.stall_port else { return };
    if !opts.switch_on_stall || port == 0 || main.trim().is_empty() || main.trim().eq_ignore_ascii_case("DIRECT") {
        return;
    }
    let password = opts.stall_password.as_str();
    if password.trim().is_empty() || password == opts.local_password || password == opts.secret {
        return;
    }
    let mut add = |base: &str, port: u16, proxy: &str| {
        add_listener(doc, base, |name| json!({
            "name": name, "type": "mixed", "listen": "127.0.0.1", "port": port, "udp": false,
            "proxy": proxy, "users": [{ "username": LOCAL_USER, "password": password }],
        }));
    };
    add("kova-stall", port, main);
    // Mode can change without a reload, and GLOBAL can select a server independently.
    if main != "GLOBAL" && let Some(global) = opts.stall_global_port && global != 0 && global != port {
        add("kova-stall-global", global, "GLOBAL");
    }
}

/// The listener of [`RuntimeOptions::ready_tunnel`]. One of Mihomo's `listeners`, not of
/// its `tunnels`: those are opened after the proxy port, so with this a port that is
/// still closed once the proxy port is open will not open at all.
fn apply_ready_tunnel(doc: &mut Mapping, opts: &RuntimeOptions) {
    let Some(tunnel) = opts.ready_tunnel else { return };
    // Takes no login, and needs none: it leads nowhere but to Kova's port.
    add_listener(doc, "kova-ready", |name| json!({
        "name": name, "type": "tunnel", "listen": "127.0.0.1", "port": tunnel.port,
        "network": ["tcp"], "target": format!("127.0.0.1:{}", tunnel.target), "proxy": "DIRECT",
    }));
}

/// Who each rule in the config belongs to, by the name Mihomo logs it under, for smart
/// routing to decide what it may do about a failure. `profile_rules`: an imported
/// profile's own rules may be corrected.
pub fn smart_scope(opts: &RuntimeOptions, profile_rules: bool) -> crate::smart::Scope {
    use crate::smart::{PROVIDERS, rule_key};
    let mut internal: std::collections::HashSet<String> = opts.tail_rules().iter().map(Rule::log_key).collect();
    internal.extend(opts.bypass_processes.iter().map(|p| rule_key("ProcessName", p)));
    // The user's torrent choice is a decision of its own; smart routing doesn't question it.
    if opts.torrent.is_some() {
        internal.extend(crate::options::TORRENT_CLIENTS.iter().map(|p| rule_key("ProcessName", p)));
    }
    internal.extend(PROVIDERS.iter().map(|p| rule_key("RuleSet", p)));
    crate::smart::Scope {
        user_rules: opts.custom_rules.iter().filter(|r| !r.disabled).map(Rule::log_key).collect(),
        preset_rules: Preset::ALL.iter().filter(|p| opts.presets.contains(p)).flat_map(|p| p.rules()).map(|r| r.log_key()).collect(),
        internal_rules: internal,
        profile_rules,
        proxy_failures: opts.smart_learn_direct,
    }
}

/// Whose each rule is in the config made with `opts`, by its place, as [`from_nodes`] and
/// [`merge_clash`] order them. `clash`: the imported profile the config was merged from,
/// `None` for one made from servers.
pub fn rule_owners(opts: &RuntimeOptions, clash: Option<&Imported>) -> Owners {
    let applies = clash.is_none() || opts.apply_rules_to_clash_profiles;
    let mut owners = Owners { head: vec![Owner::Builtin; opts.bypass_processes.len()], ..Default::default() };
    if !applies {
        return owners;
    }
    owners.head.extend(opts.owned_rules().into_iter().map(|(owner, _)| owner));
    owners.learned = opts.smart.is_some();
    let blocked_only = blocked_only(opts) && !opts.without_geodata;
    match clash {
        Some(profile) => {
            if blocked_only {
                owners.head.extend(opts.tail_rules().iter().filter(|r| r.kind != RuleKind::Match).map(|_| Owner::Builtin));
                owners.catch_all_direct = !profile.ends_without_a_server();
            }
        }
        None => {
            owners.tail = opts.tail_rules().iter().map(|r| if r.kind == RuleKind::Match && blocked_only { Owner::Preset { preset: Preset::ProxyBlockedRu } } else { Owner::Builtin }).collect();
        }
    }
    owners
}

/// Where each of the user's own rules, in the order of `custom_rules`, stands in the
/// config made with `opts` (see [`rule_owners`] for `clash`); `None` for one the config
/// leaves out: switched off, unreadable, needing routing data it has none of, or not
/// applied to the imported profile.
pub fn custom_rule_places(opts: &RuntimeOptions, clash: Option<&Imported>) -> Vec<Option<usize>> {
    let applies = clash.is_none() || opts.apply_rules_to_clash_profiles;
    let first = opts.bypass_processes.len();
    opts.custom_rule_places().into_iter().map(|place| place.filter(|_| applies).map(|place| first + place)).collect()
}

/// Address of the local Xray bridge for each bridged node.
pub type Bridges = HashMap<String, u16>;

/// Servers a generated Mihomo config can name directly (including local bridges).
pub fn node_server_targets(nodes: &[Node], plan: &Plan, profile: &str) -> ServerTargets {
    let dropped: HashSet<&str> = plan.dropped.iter().map(|(n, _)| n.as_str()).collect();
    let mut targets = rule_target::node_server_targets(profile, nodes.iter().filter(|n| !dropped.contains(n.name.as_str())));
    targets.retain(|_, name| rule_server_name(name));
    targets
}

/// Config for a profile made of share links: Kova provides groups and rules.
pub fn from_nodes(nodes: &[Node], plan: &Plan, bridges: &Bridges, opts: &RuntimeOptions) -> String {
    let dropped: Vec<&str> = plan.dropped.iter().map(|(n, _)| n.as_str()).collect();
    let mut proxies = Vec::new();
    let mut names = Vec::new();
    for n in nodes.iter().filter(|n| !dropped.contains(&n.name.as_str())) {
        let p = match bridges.get(&n.name) {
            Some(port) => {
                let mut p = json!({ "name": n.name, "type": "socks5", "server": "127.0.0.1", "port": port, "udp": true });
                if !opts.local_password.is_empty() {
                    p["username"] = json!(LOCAL_USER);
                    p["password"] = json!(opts.local_password);
                }
                p
            }
            None => to_clash(n),
        };
        proxies.push(p);
        names.push(n.name.clone());
    }

    let groups = if names.is_empty() {
        json!([{ "name": PROXY, "type": "select", "proxies": ["DIRECT"] }])
    } else {
        let mut sel = vec![AUTO.to_string(), FALLBACK.to_string()];
        sel.extend(names.iter().cloned());
        json!([
            { "name": PROXY, "type": "select", "proxies": sel },
            { "name": AUTO, "type": "url-test", "proxies": names, "url": opts.test_url(), "interval": 300, "tolerance": opts.tolerance(), "lazy": true },
            { "name": FALLBACK, "type": "fallback", "proxies": names, "url": opts.test_url(), "interval": 300, "lazy": true },
        ])
    };

    let own = opts.rules();
    let servers = if has_server_rule(&own) { node_server_targets(nodes, plan, &opts.rule_profile) } else { ServerTargets::new() };
    let (countries, country_targets) = country_groups(&own, &names, opts.test_url(), opts.tolerance());
    let groups = match groups {
        Value::Array(mut g) => {
            g.extend(countries);
            Value::Array(g)
        }
        g => g,
    };
    let known: HashSet<&str> = names.iter().map(String::as_str).chain([AUTO, FALLBACK]).chain(country_targets.iter().map(String::as_str)).collect();
    let mut rules = bypass_rules(opts);
    rules.extend(own.iter().map(|r| rule_target::for_mihomo(r, &servers, |t| known.contains(t)).to_clash(PROXY)));

    let mut doc = base(opts);
    doc["sniffer"] = if opts.sniff { sniffer() } else { json!({ "enable": false }) };
    doc["dns"] = dns(opts);
    doc["tun"] = tun(opts);
    doc["proxies"] = Value::Array(proxies);
    doc["proxy-groups"] = groups;
    let mut doc: Mapping = serde_yaml_ng::from_value(serde_yaml_ng::to_value(doc).expect("json to yaml")).expect("an object");
    apply_anti_dpi(&mut doc, opts);
    rules.extend(apply_smart(&mut doc, opts, PROXY));
    apply_stall_listener(&mut doc, opts, PROXY);
    apply_ready_tunnel(&mut doc, opts);
    rules.extend(opts.tail_rules().iter().map(|r| r.to_clash(PROXY)));
    doc.insert(Yaml::String("rules".into()), serde_yaml_ng::to_value(rules).expect("strings"));
    crate::yaml::to_string(&doc).expect("JSON values always serialise to YAML")
}

/// Keys we own in an imported Clash profile. Ports are removed so they can't clash
/// with ours; the controller is ours so the UI can talk to the core.
const STRIP: &[&str] = &[
    "port", "socks-port", "redir-port", "tproxy-port", "external-controller-tls", "external-controller-unix",
    "external-controller-pipe", "external-controller-cors", "external-doh-server", "external-ui", "external-ui-url", "external-ui-name",
    "authentication", "skip-auth-prefixes",
    // More ports of the core's own, which would listen on any address, and the Linux
    // firewall rules.
    "ss-config", "vmess-config", "tuic-server", "iptables",
    // The network adapter and firewall mark of Mihomo's own connections: the system's choice.
    "interface-name", "routing-mark",
];

/// The profile's own extra ports (`listeners`, `tunnels`, the DNS server) listen where Kova's port does: on
/// this computer only, unless LAN sharing is on. A listener with no `listen` would take
/// every address, and one with `users: []` would skip the login where Kova's ports ask
/// for one (with LAN sharing on, and always on Android, where every app can reach them):
/// it falls back to Kova's login. Blank credentials also fall back to Kova's login.
/// With LAN sharing on, listeners keep their address. Tunnels stay on this computer.
fn confine_inbounds(doc: &mut Mapping, allow_lan: bool) {
    confine_listeners(doc);
    if let Some(Yaml::Sequence(listeners)) = doc.get_mut("listeners") {
        for l in listeners.iter_mut() {
            let Yaml::Mapping(m) = l else { continue };
            if !allow_lan {
                confine_listener_address(m);
            }
            // What a user logs in with: VMess and VLESS take a UUID (the name is only a
            // label), the other listeners with a list of users a name and a password.
            // TUIC, Hysteria2 and AnyTLS give a mapping of users, which is left as it is.
            let by_uuid = m.get("type").and_then(Yaml::as_str).is_some_and(|t| t.eq_ignore_ascii_case("vmess") || t.eq_ignore_ascii_case("vless"));
            let credentials: &[&str] = if by_uuid { &["uuid"] } else { &["username", "password"] };
            if let Some(Yaml::Sequence(users)) = m.get_mut("users") {
                let blank = |v: &Yaml| v.is_null() || v.as_str() == Some("");
                users.retain(|user| match user.as_mapping() {
                    Some(user) => credentials.iter().any(|&key| user.get(key).is_some_and(|value| !blank(value))),
                    None => !blank(user),
                });
                if users.is_empty() {
                    m.remove("users");
                }
            }
        }
    }
    let loopback = |address: &str| format!("127.0.0.1:{}", address.rsplit_once(':').map_or(address, |(_, port)| port));
    // The profile's DNS server answers this computer only too, unless LAN sharing is on.
    if !allow_lan
        && let Some(Yaml::Mapping(dns)) = doc.get_mut("dns")
            && let Some(address) = dns.get("listen").and_then(Yaml::as_str).map(loopback) {
                dns.insert(Yaml::String("listen".into()), Yaml::String(address));
            }
}

fn confine_listener_address(listener: &mut Mapping) {
    let local = listener.get("listen").and_then(Yaml::as_str)
        .and_then(|host| host.parse::<IpAddr>().ok()).is_some_and(|ip| ip.is_loopback());
    if !local {
        listener.insert("listen".into(), "127.0.0.1".into());
    }
}

fn loopback_tunnel_address(address: &str) -> Option<String> {
    let address = address.trim();
    if address.parse::<SocketAddr>().is_ok_and(|address| address.ip().is_loopback()) {
        return Some(address.to_owned());
    }
    let port = address.rsplit_once(':').map_or(address, |(_, port)| port).parse::<u16>().ok()?;
    Some(format!("127.0.0.1:{port}"))
}

/// Confine the two top-level tunnel forms. Leave any explicit local bind address in place.
fn confine_tunnels(doc: &mut Mapping) {
    let Some(Yaml::Sequence(tunnels)) = doc.get_mut("tunnels") else { return };
    tunnels.retain_mut(|tunnel| {
        match tunnel {
            Yaml::String(spec) => {
                let mut parts: Vec<_> = spec.splitn(4, ',').collect();
                let Some(address) = parts.get(1).and_then(|address| loopback_tunnel_address(address)) else { return false };
                parts[1] = &address;
                *spec = parts.join(",");
            }
            Yaml::Mapping(tunnel) => {
                let Some(address) = tunnel.get("address").and_then(Yaml::as_str).and_then(loopback_tunnel_address) else { return false };
                tunnel.insert("address".into(), address.into());
            }
            _ => return false,
        }
        true
    });
}

/// Whether `url` is a web address. The scheme counts in any case.
fn is_web_address(url: &str) -> bool {
    url.split_once(':').is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
}

/// Keep TUN under Kova's settings and restrict listener masquerading to web addresses.
fn confine_listeners(doc: &mut Mapping) {
    confine_tunnels(doc);
    let Some(Yaml::Sequence(listeners)) = doc.get_mut("listeners") else { return };
    let is_type = |listener: &Yaml, kind: &str| {
        listener.get("type").and_then(Yaml::as_str).is_some_and(|value| value.eq_ignore_ascii_case(kind))
    };
    listeners.retain(|listener| !is_type(listener, "tun"));
    for l in listeners.iter_mut() {
        let tunnel = is_type(l, "tunnel");
        let Yaml::Mapping(m) = l else { continue };
        if tunnel {
            confine_listener_address(m);
        }
        if m.get("masquerade").is_some_and(|v| !v.as_str().is_some_and(is_web_address)) {
            m.remove("masquerade");
        }
    }
}

/// Files in Mihomo's folder that must never be a provider's download: the routing data is
/// linked to Kova's shared copies, and a download writes into the linked file.
const PROTECTED_FILES: [&str; 7] = ["geoip.dat", "geosite.dat", "country.mmdb", "geoip.metadb", "asn.mmdb", "geolite2-asn.mmdb", "config.yaml"];

/// Whether a provider `path` ends in one of the [`PROTECTED_FILES`] (or in no file name at
/// all), whatever the case, separators, `..` or trailing dots and spaces Windows ignores.
/// On Windows, also reserve alternate data stream and short-name spellings.
fn is_protected_path(path: &str) -> bool {
    let last = path.rsplit(['/', '\\']).next().unwrap_or_default().trim_end_matches(['.', ' ']).to_ascii_lowercase();
    last.is_empty() || last.contains([':', '~']) || PROTECTED_FILES.contains(&last.as_str())
}

/// A profile's providers must not be able to write over Kova's files. An `http` provider
/// loses its `path`, so Mihomo names the download itself (a hash of the address); any
/// provider whose path names the routing data or the config loses it too.
///
/// A provider with no type or an unknown type is treated as `http` for path handling.
fn confine_provider_paths(doc: &mut Mapping, keep_smart_paths: bool) {
    for section in ["rule-providers", "proxy-providers"] {
        let Some(Yaml::Mapping(providers)) = doc.get_mut(section) else { continue };
        for (name, p) in providers.iter_mut() {
            let Yaml::Mapping(p) = p else { continue };
            let kind = p.get("type").and_then(Yaml::as_str);
            let path = p.get("path").and_then(Yaml::as_str);
            let smart_path = keep_smart_paths && section == "rule-providers" && kind == Some("http")
                && name.as_str().is_some_and(|name| is_smart_provider_path(name, path, p.get("url").and_then(Yaml::as_str)));
            let http = !matches!(kind, Some("file" | "inline"));
            if !smart_path && (http || path.is_some_and(is_protected_path)) {
                p.remove("path");
            }
        }
    }
}

/// Kova's learned lists use a reserved local file and a loopback list server.
fn is_smart_provider_path(name: &str, path: Option<&str>, url: Option<&str>) -> bool {
    if !crate::smart::PROVIDERS.contains(&name) || path != Some(format!("./{name}.txt").as_str()) {
        return false;
    }
    url.and_then(|url| url.strip_prefix("http://127.0.0.1:"))
        .and_then(|rest| rest.split_once('/'))
        .is_some_and(|(port, list)| port.parse::<u16>().is_ok_and(|port| port != 0) && list.ends_with(&format!("/{name}.txt")))
}

/// Whether a `<<` merge key is left anywhere in `v`.
fn has_merge_key(v: &Yaml) -> bool {
    match v {
        Yaml::Mapping(m) => m.iter().any(|(k, v)| k.as_str() == Some("<<") || has_merge_key(v)),
        Yaml::Sequence(s) => s.iter().any(has_merge_key),
        Yaml::Tagged(t) => has_merge_key(&t.value),
        _ => false,
    }
}

/// Resolve the YAML merge keys (`<<`) the way Mihomo's parser does, so that what is
/// checked here is what Mihomo reads. `apply_merge` does one level at a time, so it is
/// repeated; a profile that still has a merge key after that (or that can't be merged at
/// all) is refused.
fn resolve_merges(doc: &mut Yaml) -> Result<(), GenError> {
    for _ in 0..8 {
        doc.apply_merge().map_err(|e| GenError::Yaml(format!("the profile's merge keys (<<) can't be used: {e}")))?;
        if !has_merge_key(doc) {
            return Ok(());
        }
    }
    Err(GenError::Yaml("the profile nests merge keys (<<) too deeply".into()))
}

/// Whether a key or a value anywhere in `v` has a YAML tag of its own (`!name`).
fn has_tag(v: &Yaml) -> bool {
    match v {
        Yaml::Tagged(_) => true,
        Yaml::Mapping(m) => m.iter().any(|(k, v)| has_tag(k) || has_tag(v)),
        Yaml::Sequence(s) => s.iter().any(has_tag),
        _ => false,
    }
}

/// Write every key of the mapping `v` as [`crate::fold_key`] does, and with `_` as `-`
/// where `dashes`. Two keys that come out the same are refused.
fn respell(v: &mut Yaml, dashes: bool) -> Result<(), GenError> {
    let Yaml::Mapping(m) = v else { return Ok(()) };
    let mut out = Mapping::new();
    for (mut key, value) in std::mem::take(m) {
        if let Yaml::String(k) = &mut key {
            *k = crate::fold_key(k);
            if dashes {
                *k = k.replace('_', "-");
            }
        }
        let name = key.as_str().unwrap_or_default().to_string();
        if out.insert(key, value).is_some() {
            return Err(GenError::Yaml(format!("the profile gives `{name}` twice, spelled differently")));
        }
    }
    *m = out;
    Ok(())
}

/// Canonicalize settings in sections Mihomo decodes case-insensitively. Server and
/// listener keys also accept underscores in place of hyphens.
fn spell_keys(doc: &mut Yaml) -> Result<(), GenError> {
    for (section, dashes) in [("proxies", true), ("listeners", true), ("proxy-groups", false)] {
        let Some(Yaml::Sequence(entries)) = doc.get_mut(section) else { continue };
        for entry in entries {
            respell(entry, dashes)?;
            // A listener's logins.
            if section == "listeners"
                && let Some(Yaml::Sequence(users)) = entry.get_mut("users")
            {
                users.iter_mut().try_for_each(|u| respell(u, true))?;
            }
        }
    }
    for section in ["proxy-providers", "rule-providers"] {
        let Some(Yaml::Mapping(providers)) = doc.get_mut(section) else { continue };
        for (_, p) in providers.iter_mut() {
            respell(p, false)?;
            if let Some(o) = p.get_mut("override") {
                respell(o, false)?;
            }
        }
    }
    Ok(())
}

/// Custom YAML tags are rejected because they can change how a value is interpreted.
fn merged_yaml(raw: &str) -> Result<Yaml, GenError> {
    let mut doc: Yaml = serde_yaml_ng::from_str(raw).map_err(|e| GenError::Yaml(e.to_string()))?;
    if has_tag(&doc) {
        return Err(GenError::Yaml("the profile uses YAML tags (!name), which Kova does not allow".into()));
    }
    resolve_merges(&mut doc)?;
    Ok(doc)
}

/// Reading a server list must not depend on unrelated sections like listeners.
/// The full merge still validates those before the profile can run.
pub(crate) fn server_lists(raw: &str) -> Result<Yaml, GenError> {
    let mut doc = merged_yaml(raw)?;
    if let Yaml::Mapping(root) = &mut doc {
        root.retain(|key, _| matches!(key.as_str(), Some("proxies" | "proxy-groups" | "proxy-providers")));
    }
    spell_keys(&mut doc)?;
    Ok(doc)
}

/// Resolve merges and canonicalize settings before validating the document.
fn read_yaml(raw: &str) -> Result<Yaml, GenError> {
    let mut doc = merged_yaml(raw)?;
    spell_keys(&mut doc)?;
    Ok(doc)
}

/// Keys of the `tls` section that add certificate authorities to those the whole Mihomo
/// process trusts: its connections to every server, resolver and download would then
/// accept certificates they issued. The first is Mihomo's own spelling; the second is
/// the correct one, should it come to take that too.
const TRUST_KEYS: [&str; 2] = ["custom-certifactes", "custom-certificates"];

/// Take out of `doc` the certificate authorities it adds (see [`TRUST_KEYS`]), from
/// every section called `tls` in any case. Return how many were configured.
fn remove_added_trust(doc: &mut Mapping) -> usize {
    let mut added = 0;
    for (key, section) in doc.iter_mut() {
        if key.as_str().is_some_and(|k| crate::fold_key(k) == "tls")
            && let Yaml::Mapping(tls) = section
        {
            tls.retain(|k, v| {
                let trust = k.as_str().is_some_and(|k| TRUST_KEYS.iter().any(|t| k.eq_ignore_ascii_case(t)));
                if trust {
                    let count = |v: &Yaml| v.as_str().map_or(usize::from(!v.is_null()), crate::pem_authority_count);
                    added += v.as_sequence().map_or_else(|| count(v), |entries| entries.iter().map(count).sum());
                }
                !trust
            });
        }
    }
    added
}

/// Whether the Clash config `raw` adds certificate authorities, which [`merge_clash`]
/// leaves out unless the profile is the user's own.
pub fn adds_certificate_authorities(raw: &str) -> bool {
    let Ok(Yaml::Mapping(mut doc)) = read_yaml(raw) else { return false };
    remove_added_trust(&mut doc) != 0
}

/// Prepare the authority-free form of a local import, using Mihomo's config reader so
/// aliases and merges are resolved before the count and removal.
pub(crate) fn without_certificate_authorities(raw: &str) -> Result<Option<(usize, String)>, GenError> {
    let Yaml::Mapping(mut doc) = read_yaml(raw)? else { return Err(GenError::Yaml("the profile is not a mapping".into())) };
    let count = remove_added_trust(&mut doc);
    if count == 0 {
        return Ok(None);
    }
    let body = serde_yaml_ng::to_string(&doc).map_err(|e| GenError::Yaml(e.to_string()))?;
    Ok(Some((count, body)))
}

/// Configure the UDP test from a node using Kova's normal Mihomo representation.
pub fn udp_test_config(node: &Node, proxy: std::net::SocketAddrV4, user: &str, password: &str, target: SocketAddr, client: std::net::SocketAddrV4) -> Option<String> {
    probe_config(probe_node(node)?, proxy, user, password, target, Some(client))
}

fn probe_node(node: &Node) -> Option<Yaml> {
    use crate::model::Protocol;
    if matches!(node.protocol, Protocol::Other { .. } | Protocol::Shadowsocks { plugin: Some(_), .. }) {
        return None;
    }
    serde_yaml_ng::to_value(to_clash(node)).ok()
}

/// Use the exact inline proxy entry. Some fields understood by Mihomo are lost when
/// imported into Kova's common node representation.
pub fn udp_test_clash(raw: &str, name: &str, proxy: std::net::SocketAddrV4, user: &str, password: &str, target: SocketAddr, client: std::net::SocketAddrV4) -> Option<String> {
    probe_config(probe_clash(raw, name)?, proxy, user, password, target, Some(client))
}

fn probe_clash(raw: &str, name: &str) -> Option<Yaml> {
    let doc = read_yaml(raw).ok()?;
    let doc = doc.as_mapping()?;
    // Config-wide settings which can change how the server's own address is resolved or
    // trusted cannot be run with just its entry.
    if doc.iter().any(|(key, value)| {
        key.as_str().is_some_and(|key| match crate::fold_key(key).as_str() {
            "hosts" => value.as_mapping().is_some_and(|hosts| !hosts.is_empty()),
            "tls" => value.as_mapping().is_some_and(|tls| tls.keys().any(|k| {
                k.as_str().is_some_and(|k| TRUST_KEYS.iter().any(|t| t.eq_ignore_ascii_case(k)))
            })),
            "dns" => value.as_mapping().is_some_and(|dns| dns.keys().any(|k| {
                k.as_str().is_some_and(|k| matches!(crate::fold_key(k).as_str(), "proxy-server-nameserver" | "proxy-server-nameserver-policy" | "nameserver-policy"))
            })),
            _ => false,
        })
    }) {
        return None;
    }
    let mut entries = doc.get("proxies")?.as_sequence()?.iter().filter(|entry| entry.get("name").and_then(Yaml::as_str) == Some(name));
    let entry = entries.next()?.clone();
    if entries.next().is_some() {
        return None;
    }
    let mut isolated = Mapping::new();
    isolated.insert("proxies".into(), Yaml::Sequence(vec![entry]));
    reality_mlkem(&mut isolated);
    let entry = isolated.remove("proxies")?.as_sequence_mut()?.pop()?;
    // Only copy entries whose supplied options Kova recognizes as inline settings.
    // Unknown options, including file-backed credentials and custom plugin options,
    // belong to the full profile and never go to the test process.
    let mut supplied: Value = serde_yaml_ng::from_value(entry.clone()).ok()?;
    let fields = supplied.as_object_mut()?;
    if let Some(alter_id) = fields.remove("alterid") {
        fields.insert("alterId".into(), alter_id);
    }
    let node = crate::clash::from_clash(&supplied).ok()?;
    use crate::model::Protocol;
    if matches!(node.protocol, Protocol::Other { .. } | Protocol::Shadowsocks { plugin: Some(_), .. }) {
        return None;
    }
    let modeled = to_clash(&node);
    if !supplied.as_object()?.iter().all(|(key, value)| modeled.get(key) == Some(value)) {
        return None;
    }
    Some(entry)
}

pub fn diagnosis_config(node: &Node, proxy: std::net::SocketAddrV4, user: &str, password: &str, ip: IpAddr) -> Option<String> {
    probe_config(probe_node(node)?, proxy, user, password, SocketAddr::new(ip, 443), None)
}

pub fn diagnosis_clash(raw: &str, name: &str, proxy: std::net::SocketAddrV4, user: &str, password: &str, ip: IpAddr) -> Option<String> {
    probe_config(probe_clash(raw, name)?, proxy, user, password, SocketAddr::new(ip, 443), None)
}

/// Allow only real outbound proxy types, including for raw Clash entries. Preserve
/// their options, except the name, and refuse ones that need another outbound.
fn probe_config(mut entry: Yaml, proxy: std::net::SocketAddrV4, user: &str, password: &str, target: SocketAddr, udp_client: Option<std::net::SocketAddrV4>) -> Option<String> {
    let outbound = entry.as_mapping_mut()?;
    let kind = outbound.get("type")?.as_str()?.to_ascii_lowercase();
    if !matches!(kind.as_str(), "ss" | "vmess" | "vless" | "trojan" | "hysteria2" | "tuic" | "anytls" | "wireguard" | "socks5")
        || ["dialer-proxy", "interface-name", "routing-mark"].into_iter().any(|key| outbound.contains_key(key))
        || outbound.get("server")?.as_str()?.is_empty()
    {
        return None;
    }
    const SELECTED: &str = "udp-test-server";
    outbound.insert("name".into(), SELECTED.into());
    let cidr = if target.is_ipv4() { format!("IP-CIDR,{}/32", target.ip()) } else { format!("IP-CIDR6,{}/128", target.ip()) };
    let source = match udp_client {
        Some(client) => format!("(NETWORK,UDP),(SRC-IP-CIDR,{}/32),(SRC-PORT,{})", client.ip(), client.port()),
        None => "(NETWORK,TCP),(SRC-IP-CIDR,127.0.0.1/32)".into(),
    };
    let mut doc = serde_yaml_ng::to_value(json!({
        "socks-port": proxy.port(), "bind-address": proxy.ip().to_string(), "allow-lan": false,
        "authentication": [format!("{user}:{password}")], "skip-auth-prefixes": [],
        "mode": "rule", "log-level": "info", "ipv6": true, "geo-auto-update": false,
        "rules": [format!("AND,({source},({cidr},no-resolve),(DST-PORT,{})),{SELECTED}", target.port()), "MATCH,REJECT"]
    })).ok()?;
    doc.as_mapping_mut()?.insert("proxies".into(), Yaml::Sequence(vec![entry]));
    crate::yaml::to_string(&doc).ok()
}

/// Take an imported Clash config and apply app-controlled settings on top.
pub fn merge_clash(raw: &str, opts: &RuntimeOptions) -> Result<String, GenError> {
    let Yaml::Mapping(mut doc) = read_yaml(raw)? else { return Err(GenError::Yaml("the profile is not a mapping".into())) };
    for k in STRIP {
        doc.remove(*k);
    }
    // Only the user's own config says which certificate authorities are trusted.
    if !opts.own_profile {
        remove_added_trust(&mut doc);
    }
    confine_inbounds(&mut doc, opts.allow_lan);
    // Before Kova adds its own providers, which keep the paths they are given.
    confine_provider_paths(&mut doc, false);
    let set = |doc: &mut Mapping, k: &str, v: Value| {
        doc.insert(Yaml::String(k.into()), serde_yaml_ng::to_value(v).expect("json to yaml"));
    };
    if let Value::Object(b) = base(opts) {
        for (k, v) in b {
            // Keep the profile's own geodata mode, unless the user picked a source. Its
            // download address and update settings never stay: see below.
            let user_picked_source = opts.geodata != GeoSource::Default;
            if !user_picked_source && k == "geodata-mode" && doc.contains_key(k.as_str()) {
                continue;
            }
            set(&mut doc, &k, v);
        }
    }
    // Always, and whatever the profile asks for: Mihomo's routing data files are links to
    // Kova's shared ones, so its own update could replace them for every profile and for
    // Xray. Kova updates the data itself. The profile's download address was replaced above.
    set(&mut doc, "geo-auto-update", json!(false));
    set(&mut doc, "tun", tun(opts));
    if opts.dns.override_profile || !doc.contains_key("dns") {
        set(&mut doc, "dns", dns(opts));
    }
    if !doc.contains_key("sniffer") && opts.sniff {
        set(&mut doc, "sniffer", sniffer());
    }

    let main = main_group(&doc);
    skip_addressless_wireguard(&mut doc)?;
    hide_servers(&mut doc, opts, &main);
    let own = opts.rules();
    let specific = if opts.apply_rules_to_clash_profiles && has_server_rule(&own) {
        inline_server_targets(&doc, &opts.rule_profile)
    } else {
        ServerTargets::new()
    };
    reality_mlkem(&mut doc);
    apply_anti_dpi(&mut doc, opts);
    let mut known = names_in(&doc);
    let mut ours: Vec<String> = bypass_rules(opts);
    let mut learned = Vec::new();
    if opts.apply_rules_to_clash_profiles {
        // Groups for the countries rules send traffic to, from the profile's own servers.
        let servers: Vec<String> = match doc.get("proxies") {
            Some(Yaml::Sequence(p)) => p.iter().filter(|p| inline_server(p)).filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(String::from)).collect(),
            _ => Vec::new(),
        };
        let (countries, targets) = country_groups(&own, &servers, opts.test_url(), opts.tolerance());
        if !countries.is_empty() {
            let mut groups = match doc.remove("proxy-groups") {
                Some(Yaml::Sequence(g)) => g,
                _ => Vec::new(),
            };
            groups.extend(countries.into_iter().map(|g| serde_yaml_ng::to_value(g).expect("json to yaml")));
            doc.insert(Yaml::String("proxy-groups".into()), Yaml::Sequence(groups));
        }
        known.extend(targets);
        ours.extend(own.iter().map(|r| {
            let group = if r.server.is_some() && !rule_field(&main) { "GLOBAL" } else { &main };
            rule_target::for_mihomo(r, &specific, |t| known.contains(t)).to_clash(group)
        }));
        learned = apply_smart(&mut doc, opts, &main);
    }
    if !ours.is_empty() || !learned.is_empty() {
        let mut existing = match doc.remove("rules") {
            Some(Yaml::Sequence(s)) => s,
            _ => Vec::new(),
        };
        let mut merged: Vec<Yaml> = ours.into_iter().map(Yaml::String).collect();
        let learned = learned.into_iter().map(Yaml::String);
        // Without the routing data nothing tells what is blocked: the profile's own rules
        // decide until it is there.
        if opts.apply_rules_to_clash_profiles && blocked_only(opts) && !opts.without_geodata {
            // "Only blocked sites through the proxy": only the profile's final catch-all
            // changes. Its own rules stay and keep deciding what they match; dropping them
            // would send sites the user routed on purpose (a work domain, a rule set) the
            // wrong way.
            let is_match = |r: &Yaml| r.as_str().is_some_and(is_match_rule);
            let at = if opts.smart_profile_rules { 0 } else { existing.iter().position(is_match).unwrap_or(existing.len()) };
            existing.splice(at..at, learned);
            // LAN first, as before; the catch-all of ours is the profile's own, handled below.
            merged.extend(opts.tail_rules().iter().filter(|r| r.kind != RuleKind::Match).map(|r| Yaml::String(r.to_clash(&main))));
            // The profile's catch-all stays only when it already ends the traffic itself
            // (DIRECT or a reject). Any other target is a group that sends it through a
            // server, the main group or a separate "Final"/"Others" select, so it becomes
            // DIRECT; keeping it would leave the preset doing nothing.
            match existing.iter().position(is_match) {
                Some(i) => {
                    let target = existing[i].as_str().and_then(match_target).unwrap_or_default();
                    if !["DIRECT", "REJECT", "REJECT-DROP"].iter().any(|t| target == *t) {
                        existing[i] = Yaml::String("MATCH,DIRECT".into());
                    }
                }
                None => existing.push(Yaml::String("MATCH,DIRECT".into())),
            }
            merged.extend(existing);
        } else {
            // Learned from traffic only the catch-all matched, learned sites go right before
            // it, so the profile's own rules keep deciding everything else. When smart
            // routing may also correct the profile's rules, they must come first.
            let catch_all = if opts.smart_profile_rules {
                0
            } else {
                existing.iter().position(|r| r.as_str().is_some_and(is_match_rule)).unwrap_or(existing.len())
            };
            existing.splice(catch_all..catch_all, learned);
            merged.extend(existing);
        }
        doc.insert(Yaml::String("rules".into()), Yaml::Sequence(merged));
    }
    if opts.without_geodata {
        without_geodata(&mut doc);
    }
    apply_stall_listener(&mut doc, opts, &main);
    apply_ready_tunnel(&mut doc, opts);
    crate::yaml::to_string(&doc).map_err(|e| GenError::Yaml(e.to_string()))
}

/// Whether a profile rule line is a catch-all. Mihomo reads the rule type in any case.
fn is_match_rule(r: &str) -> bool {
    r.trim_start().split(',').next().is_some_and(|t| t.trim().eq_ignore_ascii_case("MATCH")) && r.contains(',')
}

/// Where a catch-all rule line sends traffic.
fn match_target(r: &str) -> Option<String> {
    r.trim_start().split_once(',').map(|(_, t)| t.trim().to_string())
}

/// REALITY servers in an imported profile offer the post-quantum key share too, with the
/// fingerprint that has it (see [`crate::clash::REALITY_MLKEM`]).
fn reality_mlkem(doc: &mut Mapping) {
    let Some(Yaml::Sequence(proxies)) = doc.get_mut("proxies") else { return };
    for p in proxies.iter_mut() {
        let Yaml::Mapping(m) = p else { continue };
        let Some(Yaml::Mapping(r)) = m.get_mut("reality-opts") else { continue };
        r.insert(Yaml::String(crate::clash::REALITY_MLKEM.into()), Yaml::Bool(true));
        m.insert(Yaml::String("client-fingerprint".into()), Yaml::String(crate::clash::REALITY_FINGERPRINT.into()));
    }
}

/// The protocol name Kova shows for a Clash proxy `type`, as `Node::protocol_label` does.
pub fn clash_type_label(kind: &str) -> String {
    match kind.to_ascii_lowercase().as_str() {
        "vless" => "VLESS".into(),
        "vmess" => "VMess".into(),
        "trojan" => "Trojan".into(),
        "ss" => "Shadowsocks".into(),
        "hysteria2" | "hy2" => "Hysteria2".into(),
        "tuic" => "TUIC".into(),
        "wireguard" => "WireGuard".into(),
        "anytls" => "AnyTLS".into(),
        "socks5" => "SOCKS5".into(),
        "http" => "HTTP".into(),
        other => other.to_uppercase(),
    }
}

/// The Clash proxy `type` of a protocol Kova shows as `label`, for `exclude-type`.
fn clash_type_of(label: &str) -> String {
    match label.to_ascii_lowercase().as_str() {
        "shadowsocks" => "ss".into(),
        other => other.into(),
    }
}

fn visit_rule_lists(doc: &mut Mapping, mut visit: impl FnMut(&mut Vec<Yaml>)) {
    if let Some(Yaml::Sequence(rules)) = doc.get_mut("rules") {
        visit(rules);
    }
    if let Some(Yaml::Mapping(sub)) = doc.get_mut("sub-rules") {
        for (_, list) in sub.iter_mut() {
            if let Yaml::Sequence(rules) = list {
                visit(rules);
            }
        }
    }
}

/// The policy and any trailing options. SUB-RULE names a list, not a proxy.
fn rule_policy(rule: &str) -> Option<&str> {
    let (kind, rest) = rule.split_once(',')?;
    match kind.trim().to_ascii_uppercase().as_str() {
        "SUB-RULE" => None,
        "MATCH" | "FINAL" => Some(rest),
        // Their value may hold commas of its own (`a{1,3}`) and they take no options:
        // like Mihomo, read the policy after the last comma.
        "AND" | "OR" | "NOT" | "DOMAIN-REGEX" | "PROCESS-NAME-REGEX" | "PROCESS-PATH-REGEX" => Some(rest.rsplit_once(',')?.1),
        _ => Some(rest.split_once(',')?.1),
    }
}

fn replace_rule_targets(doc: &mut Mapping, removed: &HashSet<&str>, replacement: &str) {
    visit_rule_lists(doc, |rules| {
        for rule in rules {
            let Yaml::String(s) = rule else { continue };
            let Some(rest) = rule_policy(s) else { continue };
            let target = rest.split(',').next().unwrap_or_default();
            if removed.contains(target.trim()) {
                let start = s.len() - rest.len();
                s.replace_range(start..start + target.len(), replacement);
            }
        }
    });
}

/// The import preview skips addressless WireGuard entries. The running profile is
/// merged from the original YAML, so remove them here too, before hiding servers.
fn skip_addressless_wireguard(doc: &mut Mapping) -> Result<(), GenError> {
    let providers = doc.get("proxy-providers").and_then(Yaml::as_mapping).is_some_and(|p| !p.is_empty());
    let Some(Yaml::Sequence(proxies)) = doc.get_mut("proxies") else { return Ok(()) };
    let mut skipped = Vec::new();
    proxies.retain(|p| {
        if p.get("type").and_then(Yaml::as_str).is_some_and(|t| t.eq_ignore_ascii_case("wireguard"))
            && !["ip", "ipv6"].iter().any(|key| p.get(*key).and_then(Yaml::as_str).is_some_and(|ip| !ip.trim().is_empty()))
        {
            skipped.push(p.get("name").and_then(Yaml::as_str).unwrap_or_default().to_owned());
            return false;
        }
        true
    });
    if skipped.is_empty() {
        return Ok(());
    }
    let removed: HashSet<_> = skipped.iter().map(String::as_str).collect();
    let servers: HashSet<_> = proxies.iter().filter(|p| inline_server(p)).filter_map(|p| p.get("name")?.as_str().map(String::from)).collect();
    if servers.is_empty() && !providers {
        return Err(GenError::Yaml("no usable server remains after skipping WireGuard without a local address".into()));
    }
    // A missing hop must never turn a chain into a direct connection.
    let reject_dialer = |p: &mut Yaml| {
        if let Some(Yaml::String(dialer)) = p.get_mut("dialer-proxy")
            && removed.contains(dialer.as_str())
        {
            *dialer = "REJECT".into();
        }
    };
    proxies.iter_mut().for_each(reject_dialer);
    if let Some(Yaml::Mapping(providers)) = doc.get_mut("proxy-providers") {
        for (_, provider) in providers.iter_mut() {
            reject_dialer(provider);
            if let Some(over) = provider.get_mut("override") {
                reject_dialer(over);
            }
        }
    }
    if let Some(Yaml::Sequence(groups)) = doc.get_mut("proxy-groups") {
        for g in groups {
            let relay = g.get("type").and_then(Yaml::as_str).is_some_and(|t| t.eq_ignore_ascii_case("relay"));
            let Some(Yaml::Sequence(members)) = g.get_mut("proxies") else { continue };
            let missing = |m: &Yaml| m.as_str().is_some_and(|n| removed.contains(n));
            // Only prune when a real server can take over. In particular, do not
            // promote DIRECT or remove a required hop from a relay.
            if !relay && members.iter().find(|m| !missing(m)).and_then(Yaml::as_str).is_some_and(|n| servers.contains(n)) {
                members.retain(|m| !missing(m));
            } else {
                for member in members.iter_mut().filter(|m| missing(m)) {
                    *member = Yaml::String("REJECT".into());
                }
            }
        }
    }
    replace_rule_targets(doc, &removed, "REJECT");
    Ok(())
}

/// Leave the servers the user hid (by country or by protocol) out of an imported profile:
/// out of its list and its groups, and out of its server providers through their filters.
/// A group left with none rejects rather than going around the proxy. When every server
/// would go, none is hidden.
fn hide_servers(doc: &mut Mapping, opts: &RuntimeOptions, main: &str) {
    if opts.hidden_countries.is_empty() && opts.hidden_protocols.is_empty() {
        return;
    }
    let listed: Vec<(String, String)> = match doc.get("proxies") {
        Some(Yaml::Sequence(p)) => p
            .iter()
            .filter_map(|p| Some((p.get("name")?.as_str()?.to_string(), p.get("type").and_then(Yaml::as_str).unwrap_or_default().to_string())))
            .collect(),
        _ => Vec::new(),
    };
    let names: Vec<&str> = listed.iter().map(|(n, _)| n.as_str()).collect();
    let hidden: HashSet<&str> = listed.iter().filter(|(n, kind)| opts.hides(n) || opts.hides_protocol(&clash_type_label(kind))).map(|(n, _)| n.as_str()).collect();
    let has_providers = matches!(doc.get("proxy-providers"), Some(Yaml::Mapping(m)) if !m.is_empty());
    if !hidden.is_empty() && (hidden.len() < names.len() || has_providers) {
        if let Some(Yaml::Sequence(p)) = doc.get_mut("proxies") {
            p.retain(|p| !p.get("name").and_then(|n| n.as_str()).is_some_and(|n| hidden.contains(n)));
            // A server that connected through a hidden one connects directly instead.
            for p in p.iter_mut() {
                if let Yaml::Mapping(m) = p
                    && m.get("dialer-proxy").and_then(Yaml::as_str).is_some_and(|d| hidden.contains(d))
                {
                    m.remove("dialer-proxy");
                }
            }
        }
        // Rules that sent traffic straight to a hidden server use the main group instead;
        // Mihomo refuses a config whose rule names a server it doesn't have.
        replace_rule_targets(doc, &hidden, main);
        if let Some(Yaml::Sequence(groups)) = doc.get_mut("proxy-groups") {
            for g in groups {
                let uses_more = matches!(g.get("use"), Some(Yaml::Sequence(u)) if !u.is_empty()) || g.get("include-all").and_then(Yaml::as_bool) == Some(true);
                if let Some(Yaml::Sequence(members)) = g.get_mut("proxies") {
                    let before = members.len();
                    members.retain(|m| !m.as_str().is_some_and(|m| hidden.contains(m)));
                    if members.is_empty() && before > 0 && !uses_more {
                        members.push(Yaml::String("REJECT".into()));
                    }
                }
            }
        }
    }
    let filter = country_filter(&opts.hidden_countries);
    let types: Vec<String> = opts.hidden_protocols.iter().map(|l| clash_type_of(l)).collect();
    if let Some(Yaml::Mapping(providers)) = doc.get_mut("proxy-providers") {
        for (_, p) in providers.iter_mut() {
            let Yaml::Mapping(p) = p else { continue };
            if !filter.is_empty() {
                let joined = match p.get("exclude-filter").and_then(Yaml::as_str) {
                    Some(old) if !old.is_empty() => format!("{old}`{filter}"),
                    _ => filter.clone(),
                };
                p.insert(Yaml::String("exclude-filter".into()), Yaml::String(joined));
            }
            if !types.is_empty() {
                let joined = match p.get("exclude-type").and_then(Yaml::as_str) {
                    Some(old) if !old.is_empty() => format!("{old}|{}", types.join("|")),
                    _ => types.join("|"),
                };
                p.insert(Yaml::String("exclude-type".into()), Yaml::String(joined));
            }
        }
    }
}

/// Take out of an imported profile everything that would make Mihomo load the routing
/// data: GEOSITE and GEOIP rules (also inside AND/OR/NOT ones), `geosite:` DNS policies
/// and the GeoIP fallback filter. What those rules decided then falls to the profile's
/// catch-all until the data is there.
fn without_geodata(doc: &mut Mapping) {
    let needs_geo = |s: &str| {
        let u = s.to_ascii_uppercase();
        u.contains("GEOSITE,") || u.contains("GEOIP,") || u.contains("GEOSITE:") || u.contains("GEOIP:")
    };
    let strip = |rules: &mut Vec<Yaml>| rules.retain(|r| !r.as_str().is_some_and(needs_geo));
    visit_rule_lists(doc, strip);
    for (section, keys) in [
        ("dns", &["fake-ip-filter"][..]),
        ("sniffer", &["skip-domain", "force-domain", "skip-src-address", "skip-dst-address"][..]),
    ] {
        for key in keys {
            if let Some(Yaml::Sequence(list)) = doc.get_mut(section).and_then(|v| v.get_mut(*key)) {
                strip(list);
            }
        }
    }
    if let Some(Yaml::Mapping(dns)) = doc.get_mut("dns") {
        if let Some(Yaml::Mapping(policy)) = dns.get_mut("nameserver-policy") {
            policy.retain(|k, _| !k.as_str().is_some_and(needs_geo));
        }
        if let Some(Yaml::Mapping(filter)) = dns.get_mut("fallback-filter") {
            filter.insert(Yaml::String("geoip".into()), Yaml::Bool(false));
            filter.remove("geosite");
        }
    }
    doc.insert(Yaml::String("geo-auto-update".into()), Yaml::Bool(false));
}

/// Settings excluded from privileged configs, including extra controller channels,
/// file serving, and unmanaged listeners or network settings.
const SERVICE_STRIP: &[&str] = &[
    "external-ui", "external-ui-url", "external-ui-name", "external-controller-tls", "external-controller-unix",
    "external-controller-pipe", "external-controller-cors", "external-doh-server",
    "ss-config", "vmess-config", "tuic-server", "iptables", "interface-name", "routing-mark",
];

/// Prepare a config for the privileged service. Require a loopback controller with a
/// secret, remove unmanaged settings, and keep provider paths away from managed files.
pub fn sanitize_for_service(raw: &str) -> Result<String, GenError> {
    let Yaml::Mapping(mut doc) = read_yaml(raw)? else { return Err(GenError::Yaml("the profile is not a mapping".into())) };
    for k in SERVICE_STRIP {
        doc.remove(*k);
    }
    confine_listeners(&mut doc);
    confine_provider_paths(&mut doc, true);
    // Mihomo's own update would write over the files the service keeps.
    doc.insert("geo-auto-update".into(), false.into());
    // Mihomo may keep its own clock by NTP, but setting the system's needs the rights only
    // the service has: no config gets to change the time for every account.
    if let Some(Yaml::Mapping(ntp)) = doc.get_mut("ntp") {
        ntp.insert(Yaml::String("write-to-system".into()), Yaml::Bool(false));
    }
    let secret = doc.get("secret").and_then(|s| s.as_str()).unwrap_or_default();
    if secret.len() < 16 {
        return Err(GenError::Yaml("the controller secret is missing or too short".into()));
    }
    controller_port(&doc)?;
    crate::yaml::to_string(&doc).map_err(|e| GenError::Yaml(e.to_string()))
}

fn controller_port(doc: &Mapping) -> Result<u16, GenError> {
    doc.get("external-controller")
        .and_then(Yaml::as_str)
        .and_then(|c| c.strip_prefix("127.0.0.1:"))
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port != 0)
        .ok_or_else(|| GenError::Yaml("the controller must listen on 127.0.0.1 with a nonzero port".into()))
}

/// Where a config asked for its controller, and with which secret.
#[derive(Debug, Clone, PartialEq)]
pub struct Controller {
    pub port: u16,
    pub secret: String,
}

/// Give a sanitised config another controller port and secret, and say which it asked
/// for. The Kova service runs Mihomo's controller on a port and with a secret of its
/// own, and answers on the asked-for ones itself, passing on only what Kova needs: the
/// asked-for secret is in the user's data folder, where every program of that account
/// can read it.
pub fn move_controller(sanitized: &str, port: u16, secret: &str) -> Result<(String, Controller), GenError> {
    let mut doc: Mapping = serde_yaml_ng::from_str(sanitized).map_err(|e| GenError::Yaml(e.to_string()))?;
    let asked = Controller {
        port: controller_port(&doc)?,
        secret: doc.get("secret").and_then(Yaml::as_str).unwrap_or_default().to_string(),
    };
    doc.insert(Yaml::String("external-controller".into()), Yaml::String(format!("127.0.0.1:{port}")));
    doc.insert(Yaml::String("secret".into()), Yaml::String(secret.into()));
    let moved = crate::yaml::to_string(&doc).map_err(|e| GenError::Yaml(e.to_string()))?;
    Ok((moved, asked))
}

/// Give a sanitised config the routing data addresses of `source`, whatever it named:
/// the service's Mihomo downloads from them when a file is missing.
pub fn set_geox_url(sanitized: &str, source: &GeoSource) -> Result<String, GenError> {
    let mut doc: Mapping = serde_yaml_ng::from_str(sanitized).map_err(|e| GenError::Yaml(e.to_string()))?;
    doc.insert(Yaml::String("geox-url".into()), serde_yaml_ng::to_value(geox_url(source)).expect("json to yaml"));
    crate::yaml::to_string(&doc).map_err(|e| GenError::Yaml(e.to_string()))
}

/// `config`, the one Mihomo runs, with nothing left that leads to a server, for the core
/// that stays after a disconnect: no servers, server providers or groups (and so none of
/// their health checks), no rule list that is downloaded, nothing sent to a proxy by a
/// listener, a tunnel, a resolver or the clock, and `MATCH,DIRECT` as the only rule. What
/// it listens on, TUN and DNS stay as they were, so loading it keeps the direct
/// connections.
pub fn direct_only(config: &str) -> Result<String, GenError> {
    let Yaml::Mapping(mut doc) = read_yaml(config)? else { return Err(GenError::Yaml("the profile is not a mapping".into())) };
    for k in ["proxies", "proxy-providers", "proxy-groups", "sub-rules"] {
        doc.remove(k);
    }
    doc.insert("mode".into(), "direct".into());
    doc.insert("rules".into(), Yaml::Sequence(vec!["MATCH,DIRECT".into()]));
    // A downloaded rule list becomes one given here that matches nothing real: DNS and
    // TUN settings may name it, and Mihomo refuses a name it doesn't have.
    if let Some(Yaml::Mapping(providers)) = doc.get_mut("rule-providers") {
        for (_, p) in providers.iter_mut() {
            let Yaml::Mapping(m) = p else { continue };
            if !matches!(m.get("type").and_then(Yaml::as_str), Some("file" | "inline")) {
                empty_rule_list(p);
            }
        }
    }
    // Mihomo reads a listener's keys without regard to case, the nested ones too.
    if let Some(listeners) = doc.get_mut("listeners") {
        remove_keys(listeners, &["proxy", "rule"]);
    }
    if let Some(Yaml::Sequence(tunnels)) = doc.get_mut("tunnels") {
        for t in tunnels.iter_mut() {
            match t {
                // "tcp/udp,127.0.0.1:6553,1.1.1.1:53,Proxy": the last part is the proxy.
                Yaml::String(s) => *s = s.split(',').take(3).collect::<Vec<_>>().join(","),
                other => remove_keys(other, &["proxy"]),
            }
        }
    }
    if let Some(ntp) = doc.get_mut("ntp") {
        remove_keys(ntp, &["dialer-proxy"]);
    }
    if let Some(Yaml::Mapping(dns)) = doc.get_mut("dns") {
        for k in ["default-nameserver", "nameserver", "fallback", "proxy-server-nameserver", "direct-nameserver", "nameserver-policy", "proxy-server-nameserver-policy"] {
            if let Some(v) = dns.get_mut(k) {
                resolve_directly(v);
            }
        }
    }
    crate::yaml::to_string(&doc).map_err(|e| GenError::Yaml(e.to_string()))
}

/// Put in the rule provider `p`'s place a list given here, of the same behaviour, that
/// matches nothing real.
fn empty_rule_list(p: &mut Yaml) {
    let behavior = p.get("behavior").and_then(Yaml::as_str).map_or_else(|| "domain".into(), str::to_ascii_lowercase);
    let nothing = match behavior.as_str() {
        "ipcidr" => "192.0.2.1/32",
        "classical" => "DOMAIN,kova.invalid",
        _ => "kova.invalid",
    };
    *p = serde_yaml_ng::to_value(json!({ "type": "inline", "behavior": behavior, "payload": [nothing] })).expect("json to yaml");
}

/// Take the keys named in `names` out of every mapping in `v`, whatever their case.
fn remove_keys(v: &mut Yaml, names: &[&str]) {
    match v {
        Yaml::Mapping(m) => {
            m.retain(|k, _| !k.as_str().is_some_and(|k| names.iter().any(|n| k.eq_ignore_ascii_case(n))));
            m.iter_mut().for_each(|(_, v)| remove_keys(v, names));
        }
        Yaml::Sequence(s) => s.iter_mut().for_each(|v| remove_keys(v, names)),
        _ => {}
    }
}

/// Take the proxy a resolver's address names (`https://1.1.1.1/dns-query#Proxy&h3=true`)
/// out of every address in `v`. What follows the `#` with a `=` is a setting and stays.
fn resolve_directly(v: &mut Yaml) {
    match v {
        Yaml::String(s) => {
            if let Some((address, rest)) = s.split_once('#') {
                let settings = rest.split('&').filter(|p| p.contains('=')).collect::<Vec<_>>().join("&");
                *s = if settings.is_empty() { address.to_string() } else { format!("{address}#{settings}") };
            }
        }
        Yaml::Sequence(s) => s.iter_mut().for_each(resolve_directly),
        Yaml::Mapping(m) => m.iter_mut().for_each(|(_, v)| resolve_directly(v)),
        _ => {}
    }
}

/// The sections a loaded config may differ in from the one Mihomo runs: servers, groups
/// and rules.
const ROUTING_SECTIONS: [&str; 6] = ["proxies", "proxy-groups", "proxy-providers", "rules", "sub-rules", "rule-providers"];

/// Whether `new` differs from `old` only in its servers, groups and rules (and the mode,
/// which Kova sets itself) and, with `dns_policy`, in which resolvers answer for which
/// names (the routing presets set that). Anything else, TUN and the ports above all,
/// needs the core started anew.
pub fn only_routing_differs(old: &str, new: &str, dns_policy: bool) -> bool {
    let rest = |text: &str| -> Option<Mapping> {
        let mut doc: Mapping = serde_yaml_ng::from_str(text).ok()?;
        for k in ROUTING_SECTIONS.iter().chain(&["mode"]) {
            doc.remove(*k);
        }
        if dns_policy
            && let Some(Yaml::Mapping(dns)) = doc.get_mut("dns")
        {
            dns.remove("nameserver-policy");
        }
        Some(doc)
    };
    matches!((rest(old), rest(new)), (Some(a), Some(b)) if a == b)
}

/// What a config says about each server: its definitions by name (a provider's with the
/// provider's own settings), each with the server it is reached through. `None` for a
/// config that can't be read.
type Servers = std::collections::BTreeMap<String, Vec<(String, Option<String>)>>;

fn servers_of(config: &str, files: &[(String, String)]) -> Option<Servers> {
    let doc: Mapping = serde_yaml_ng::from_str(config).ok()?;
    let text = |v: &Yaml| serde_yaml_ng::to_string(v).ok();
    let field = |v: &Yaml, k: &str| v.get(k).and_then(Yaml::as_str).map(String::from);
    let mut out = Servers::new();
    for p in doc.get("proxies").and_then(Yaml::as_sequence).into_iter().flatten() {
        let Some(name) = field(p, "name") else { continue };
        out.entry(name).or_default().push((text(p)?, field(p, "dialer-proxy")));
    }
    let Some(Yaml::Mapping(providers)) = doc.get("proxy-providers") else { return Some(out) };
    for (provider_name, provider) in providers {
        let over = provider.get("override");
        // Rewritten names can't be followed: such servers are never vouched for.
        let renamed = over.is_some_and(|o| ["additional-prefix", "additional-suffix", "proxy-name"].iter().any(|k| o.get(k).is_some()));
        let settings = text(provider)?;
        let path = field(provider, "path").unwrap_or_default();
        let list = files.iter().find(|(file, _)| path.trim_start_matches("./") == file).map(|(_, list)| list.as_str());
        // The provider itself, under a name no server can have, so that a change to it is
        // seen where its servers aren't listed here.
        let unlisted = if renamed { list.unwrap_or_default() } else { "" };
        out.entry(format!("\0{}", provider_name.as_str().unwrap_or_default())).or_default().push((format!("{settings}---\n{unlisted}"), None));
        let Some(list) = list.filter(|_| !renamed) else { continue };
        // A list that can't be read as Mihomo reads it vouches for none of its servers.
        let Ok(list) = read_yaml(list) else { continue };
        for p in list.get("proxies").and_then(Yaml::as_sequence).into_iter().flatten() {
            let Some(name) = field(p, "name") else { continue };
            let dialer = over.and_then(|o| field(o, "dialer-proxy")).or_else(|| field(provider, "dialer-proxy")).or_else(|| field(p, "dialer-proxy"));
            out.entry(name).or_default().push((format!("{settings}---\n{}", text(p)?), dialer));
        }
    }
    Some(out)
}

/// Whether the config has a `relay` group, which chains its members.
fn has_relay(config: &str) -> bool {
    serde_yaml_ng::from_str::<Yaml>(config)
        .ok()
        .and_then(|d| d.get("proxy-groups").and_then(Yaml::as_sequence).map(|g| g.iter().any(|g| g.get("type").and_then(Yaml::as_str).is_some_and(|t| t.eq_ignore_ascii_case("relay")))))
        .unwrap_or(false)
}

/// What a config loaded into a running Mihomo changes about how rules are matched.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RuleChanges {
    /// The `sub-rules` differ.
    pub sub_rules: bool,
    /// Rule providers that are new or defined otherwise.
    pub providers: HashSet<String>,
    /// Values (lower case) of the new config's address rules that never look a name up
    /// (`no-resolve`).
    pub no_resolve: HashSet<String>,
}

/// `None` when `new` has the rules, sub-rules and rule providers of `old`.
pub fn rule_changes(old: &str, new: &str) -> Option<RuleChanges> {
    let read = |text: &str| serde_yaml_ng::from_str::<Yaml>(text).ok();
    // What can't be read counts as changed.
    let (Some(old), Some(new)) = (read(old), read(new)) else { return Some(RuleChanges { sub_rules: true, ..Default::default() }) };
    if ["rules", "sub-rules", "rule-providers"].iter().all(|k| old.get(k) == new.get(k)) {
        return None;
    }
    let providers = new
        .get("rule-providers")
        .and_then(Yaml::as_mapping)
        .into_iter()
        .flatten()
        .filter(|(name, def)| old.get("rule-providers").and_then(|p| p.get(*name)) != Some(*def))
        .filter_map(|(name, _)| name.as_str().map(String::from))
        .collect();
    let (mut no_resolve, mut resolve) = (HashSet::new(), HashSet::new());
    for rule in new.get("rules").and_then(Yaml::as_sequence).into_iter().flatten().filter_map(Yaml::as_str) {
        let parts: Vec<&str> = rule.split(',').map(str::trim).collect();
        let [kind, value, rest @ ..] = parts.as_slice() else { continue };
        if !["IP-CIDR", "IP-CIDR6", "GEOIP"].iter().any(|k| kind.eq_ignore_ascii_case(k)) {
            continue;
        }
        let set = if rest.iter().any(|p| p.eq_ignore_ascii_case("no-resolve")) { &mut no_resolve } else { &mut resolve };
        set.insert(value.to_ascii_lowercase());
    }
    no_resolve.retain(|v| !resolve.contains(v));
    Some(RuleChanges { sub_rules: old.get("sub-rules") != new.get("sub-rules"), providers, no_resolve })
}

/// After the config `old` gave way to `new` in a running Mihomo (`*_files`: the providers'
/// lists each reads): `None` when every server is as it was, else the names of those that
/// are, to the letter, and are reached the same way. A connection through any other server
/// uses one that is gone or has changed. When that can't be told, no name is returned;
/// also with a `relay` group in either config, whose chain a connection doesn't show.
pub fn unchanged_servers(old: &str, old_files: &[(String, String)], new: &str, new_files: &[(String, String)]) -> Option<HashSet<String>> {
    let differ = || (old != new || old_files != new_files).then(HashSet::new);
    if has_relay(old) || has_relay(new) {
        return differ();
    }
    let (Some(mut was), Some(mut is)) = (servers_of(old, old_files), servers_of(new, new_files)) else {
        return differ();
    };
    for list in was.values_mut().chain(is.values_mut()) {
        list.sort();
    }
    if was == is {
        return None;
    }
    let mut kept: HashSet<String> = is.iter().filter(|(name, def)| !name.starts_with('\0') && was.get(*name) == Some(def)).map(|(name, _)| name.clone()).collect();
    // A server reached through one that changed (or through a group) changed with it.
    loop {
        let lost: Vec<String> = kept.iter().filter(|name| is[*name].iter().any(|(_, dialer)| dialer.as_ref().is_some_and(|d| d != "DIRECT" && !kept.contains(d)))).cloned().collect();
        if lost.is_empty() {
            return Some(kept);
        }
        for name in lost {
            kept.remove(&name);
        }
    }
}

/// The groups of `old` that `new` no longer has or defines otherwise: what may be chosen
/// differs (members, providers, filters, type, ...). How a group measures its servers or
/// is shown doesn't count. `old` and `new` are configs Kova wrote.
pub fn changed_groups(old: &str, new: &str) -> HashSet<String> {
    const MEASURES: [&str; 8] = ["url", "interval", "tolerance", "lazy", "timeout", "max-failed-times", "icon", "hidden"];
    let groups = |text: &str| -> HashMap<String, Mapping> {
        let doc = serde_yaml_ng::from_str::<Yaml>(text).unwrap_or_default();
        let list = doc.get("proxy-groups").and_then(Yaml::as_sequence);
        list.into_iter()
            .flatten()
            .filter_map(|g| {
                let mut m = g.as_mapping()?.clone();
                m.retain(|k, _| !k.as_str().is_some_and(|k| MEASURES.contains(&k)));
                Some((g.get("name")?.as_str()?.to_string(), m))
            })
            .collect()
    };
    let is = groups(new);
    groups(old).into_iter().filter(|(name, was)| is.get(name) != Some(was)).map(|(name, _)| name).collect()
}

/// The `http` proxy providers of a Clash profile as (name, url).
pub fn http_providers(raw: &str) -> Vec<(String, String)> {
    http_entries(raw, "proxy-providers")
}

/// The `http` rule providers of a Clash profile as (name, url).
pub fn http_rule_providers(raw: &str) -> Vec<(String, String)> {
    http_entries(raw, "rule-providers")
}

/// Replace the rule providers in `names` with lists that match nothing, so that Mihomo
/// does not fetch their addresses (nor send them their `header` through their `proxy`).
pub fn close_rule_providers(raw: &str, names: &[String]) -> Result<String, GenError> {
    let mut doc = read_yaml(raw)?;
    if let Some(Yaml::Mapping(providers)) = doc.get_mut("rule-providers") {
        for (k, p) in providers.iter_mut() {
            if !names.contains(&key_name(k)) {
                continue;
            }
            empty_rule_list(p);
        }
    }
    crate::yaml::to_string(&doc).map_err(|e| GenError::Yaml(e.to_string()))
}

fn http_entries(raw: &str, section: &str) -> Vec<(String, String)> {
    let Ok(doc) = read_yaml(raw) else { return Vec::new() };
    let Some(Yaml::Mapping(providers)) = doc.get(section) else { return Vec::new() };
    providers
        .iter()
        .filter_map(|(k, v)| {
            let url = v.get("url")?.as_str()?;
            let http = v.get("type").and_then(Yaml::as_str).is_none_or(|t| t == "http");
            (http && is_web_address(url)).then(|| (key_name(k), url.to_string()))
        })
        .collect()
}

/// A provider's name, whatever kind of YAML key gives it: Mihomo takes `1:` and `true:`
/// as names too, and such a provider must not slip past the ones matched by name.
fn key_name(key: &Yaml) -> String {
    match key {
        Yaml::String(s) => s.clone(),
        other => serde_yaml_ng::to_string(other).unwrap_or_default().trim_end().to_string(),
    }
}

/// `raw` written out again in one style, so two documents that differ only in comments or
/// layout compare equal; order and every value stay. Text that isn't YAML is kept as it is.
pub fn canonical_yaml(raw: &str) -> String {
    serde_yaml_ng::from_str::<Yaml>(raw).and_then(|d| serde_yaml_ng::to_string(&d)).unwrap_or_else(|_| raw.to_string())
}

/// The `global-ua` a profile asks Mihomo to download its providers with.
pub fn global_ua(raw: &str) -> Option<String> {
    read_yaml(raw).ok()?.get("global-ua")?.as_str().map(str::to_string)
}

/// Where Kova keeps a provider's downloaded servers, relative to Mihomo's home directory.
pub fn provider_file(name: &str) -> String {
    let h = name.bytes().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(b)).wrapping_mul(0x100000001b3));
    format!("providers/kova-{h:016x}.yaml")
}

/// Whether `path` is one of those files and nothing else: the name [`provider_file`]
/// makes, to the letter. The Kova service writes the lists the app sends it under
/// these names with system rights, so a name must not be able to lead anywhere else.
pub fn is_provider_file(path: &str) -> bool {
    path.strip_prefix("providers/kova-")
        .and_then(|rest| rest.strip_suffix(".yaml"))
        .is_some_and(|hash| hash.len() == 16 && hash.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

/// Whether a provider's download holds a nonempty list of server mappings.
pub fn provider_has_servers(text: &str) -> bool {
    provider_servers(text).is_ok()
}

fn provider_servers(raw: &str) -> Result<Vec<Yaml>, GenError> {
    let mut doc = read_yaml(raw)?;
    let Some(proxies) = doc.get_mut("proxies").and_then(Yaml::as_sequence_mut) else {
        return Err(GenError::Yaml("the provider has no list of servers".into()));
    };
    if proxies.is_empty() || !proxies.iter().all(Yaml::is_mapping) {
        return Err(GenError::Yaml("the provider must contain a nonempty list of server mappings".into()));
    }
    Ok(std::mem::take(proxies))
}

/// Validate a managed provider list before writing it into the service's home.
pub fn sanitize_provider_for_service(raw: &str) -> Result<String, GenError> {
    let mut provider = Mapping::new();
    provider.insert("proxies".into(), Yaml::Sequence(provider_servers(raw)?));
    crate::yaml::to_string(&provider).map_err(|e| GenError::Yaml(e.to_string()))
}

/// Make the http providers named in `names` read the file Kova downloaded (`provider_file`)
/// instead of fetching their URL. Mihomo then needs no network to list the servers, so a
/// provider that can't be reached from inside the VPN (or at start, before it is up)
/// can't leave every group empty. Filter, override and health-check stay as they were.
pub fn localize_providers(raw: &str, names: &[String]) -> Result<String, GenError> {
    localize_providers_closed(raw, names, &[])
}

/// [`localize_providers`], where the providers in `refused` (a subset of `names`) read a
/// file that holds one server that can't connect. They must fail closed: a group left with
/// no server gets Mihomo's built-in DIRECT, so nothing may filter that server away. Their
/// `filter`, `exclude-filter`, `exclude-type` and `override` go, and a group that uses
/// only refused providers gets `REJECT` as a server of its own.
pub fn localize_providers_closed(raw: &str, names: &[String], refused: &[String]) -> Result<String, GenError> {
    let mut doc = read_yaml(raw)?;
    if let Some(Yaml::Mapping(providers)) = doc.get_mut("proxy-providers") {
        for (k, v) in providers.iter_mut() {
            let Yaml::Mapping(m) = v else { continue };
            let name = &key_name(k);
            if !names.contains(name) {
                continue;
            }
            for key in ["url", "proxy", "header", "interval", "size-limit"] {
                m.remove(key);
            }
            if refused.iter().any(|n| n == name) {
                for key in ["filter", "exclude-filter", "exclude-type", "override"] {
                    m.remove(key);
                }
            }
            m.insert(Yaml::String("type".into()), Yaml::String("file".into()));
            m.insert(Yaml::String("path".into()), Yaml::String(format!("./{}", provider_file(name))));
        }
    }
    if !refused.is_empty()
        && let Some(Yaml::Sequence(groups)) = doc.get_mut("proxy-groups")
    {
        for g in groups.iter_mut() {
            let Yaml::Mapping(g) = g else { continue };
            let uses: Vec<String> = match g.get("use") {
                Some(Yaml::Sequence(u)) => u.iter().map(key_name).collect(),
                _ => Vec::new(),
            };
            if uses.is_empty() || !uses.iter().all(|u| refused.contains(u)) {
                continue;
            }
            match g.get_mut("proxies") {
                Some(Yaml::Sequence(p)) => {
                    if !p.iter().any(|x| x.as_str() == Some("REJECT")) {
                        p.push(Yaml::String("REJECT".into()));
                    }
                }
                _ => {
                    g.insert(Yaml::String("proxies".into()), Yaml::Sequence(vec![Yaml::String("REJECT".into())]));
                }
            }
        }
    }
    crate::yaml::to_string(&doc).map_err(|e| GenError::Yaml(e.to_string()))
}

fn has_server_rule(rules: &[Rule]) -> bool {
    rules.iter().any(|r| r.server.is_some())
}

fn rule_field(name: &str) -> bool {
    !name.is_empty() && name.trim() == name && !name.contains(',') && !name.contains(char::is_control)
}

const RESERVED_NAMES: &[&str] = &[PROXY, AUTO, FALLBACK, "DIRECT", "REJECT", "REJECT-DROP", "PASS", "PASS-RULE", "COMPATIBLE", "GLOBAL", ANTI_DPI_PROXY];

/// Preserve saved selections unless the name collides with a group or built-in policy.
pub(crate) fn reserved_server_name(name: &str) -> bool {
    RESERVED_NAMES.contains(&name)
        || name.strip_suffix(" · fastest").is_some_and(|code| code.len() == 2 && code.bytes().all(|c| c.is_ascii_uppercase()))
}

pub(crate) fn rule_server_name(name: &str) -> bool {
    rule_field(name)
        && !RESERVED_NAMES.iter().any(|reserved| reserved.eq_ignore_ascii_case(name))
        && !name.starts_with(COUNTRY)
        && !name.ends_with(" · fastest")
}

/// Imported Clash configs can name inline proxies directly. Servers that exist only
/// inside proxy providers are reachable through their groups.
pub fn clash_server_targets(raw: &str, opts: &RuntimeOptions) -> Result<ServerTargets, GenError> {
    let Yaml::Mapping(mut doc) = read_yaml(raw)? else { return Err(GenError::Yaml("the profile is not a mapping".into())) };
    if !opts.own_profile {
        remove_added_trust(&mut doc);
    }
    let main = main_group(&doc);
    skip_addressless_wireguard(&mut doc)?;
    hide_servers(&mut doc, opts, &main);
    Ok(inline_server_targets(&doc, &opts.rule_profile))
}

fn inline_server(proxy: &Yaml) -> bool {
    proxy.get("server").and_then(Yaml::as_str).is_some_and(|s| !s.trim().is_empty())
        && proxy.get("type").and_then(Yaml::as_str).is_some_and(crate::clash::server_type)
}

fn inline_server_targets(doc: &Mapping, profile: &str) -> ServerTargets {
    let groups: HashSet<&str> = doc.get("proxy-groups").and_then(Yaml::as_sequence).into_iter().flatten()
        .filter_map(|g| g.get("name")?.as_str()).collect();
    let proxies = doc.get("proxies").and_then(Yaml::as_sequence).into_iter().flatten()
        .filter_map(|p| Some((p.get("name")?.as_str()?, p)));
    // Include all entries when checking for ambiguous names and identities.
    let proxies: Vec<_> = proxies.collect();
    let names: HashSet<&str> = proxies.iter()
        .filter(|(name, p)| rule_server_name(name) && !groups.contains(name) && inline_server(p))
        .map(|(name, _)| *name).collect();
    let mut targets = rule_target::server_targets(profile, proxies.into_iter().map(|(name, p)| (name, serde_json::to_value(p).ok())));
    targets.retain(|_, name| names.contains(name.as_str()));
    targets
}

/// A url-test group for each country the rules send traffic to (`country:US`), made of
/// `servers` in that country, and the targets that got one. A country with no servers
/// gets none, so its rules fall back to the main group.
fn country_groups(rules: &[Rule], servers: &[String], test_url: &str, tolerance: u32) -> (Vec<Value>, Vec<String>) {
    let mut groups = Vec::new();
    let mut targets: Vec<String> = Vec::new();
    for r in rules.iter().filter(|r| r.server.is_none()) {
        let Some(code) = r.target.strip_prefix(COUNTRY) else { continue };
        if targets.contains(&r.target) {
            continue;
        }
        let members: Vec<&String> = servers.iter().filter(|s| country_of(s).as_deref() == Some(code)).collect();
        if members.is_empty() {
            continue;
        }
        groups.push(json!({ "name": country_group(code), "type": "url-test", "proxies": members, "url": test_url, "interval": 300, "tolerance": tolerance, "lazy": true }));
        targets.push(r.target.clone());
    }
    (groups, targets)
}

/// The proxy Mihomo dials servers through when Anti-DPI is on (see [`RuntimeOptions::anti_dpi`]).
pub const ANTI_DPI_PROXY: &str = "Kova anti-DPI";

/// With Anti-DPI, add the local Xray as a proxy and dial every server through it
/// (`dialer-proxy`), so the connection to the server carries the anti-DPI changes.
/// Kova's own local SOCKS hops (the Xray bridge) are left as they are, and so is a
/// server that already names its own dialer.
fn apply_anti_dpi(doc: &mut Mapping, opts: &RuntimeOptions) {
    let Some(port) = opts.anti_dpi_port else { return };
    // Servers that come from provider files: Mihomo applies `override` to each of them.
    if let Some(Yaml::Mapping(providers)) = doc.get_mut("proxy-providers") {
        for (_, p) in providers.iter_mut() {
            let Yaml::Mapping(p) = p else { continue };
            let key = Yaml::String("override".into());
            if !matches!(p.get(&key), Some(Yaml::Mapping(_))) {
                p.insert(key.clone(), Yaml::Mapping(Mapping::new()));
            }
            if let Some(Yaml::Mapping(o)) = p.get_mut(&key)
                && !o.contains_key("dialer-proxy") {
                    o.insert(Yaml::String("dialer-proxy".into()), Yaml::String(ANTI_DPI_PROXY.into()));
                }
        }
    }
    if !matches!(doc.get("proxies"), Some(Yaml::Sequence(_))) {
        doc.insert(Yaml::String("proxies".into()), Yaml::Sequence(Vec::new()));
    }
    let Some(Yaml::Sequence(proxies)) = doc.get_mut("proxies") else { return };
    for p in proxies.iter_mut() {
        let Yaml::Mapping(m) = p else { continue };
        // Kova's own bridge: SOCKS on loopback with Kova's login (or with none, when there
        // is no login at all).
        let str_of = |k: &str| m.get(k).and_then(|v| v.as_str()).unwrap_or_default().to_string();
        let ours = str_of("type") == "socks5"
            && str_of("server") == "127.0.0.1"
            && (str_of("username") == LOCAL_USER || (opts.local_password.is_empty() && str_of("username").is_empty()));
        if !ours && !m.contains_key("dialer-proxy") {
            m.insert(Yaml::String("dialer-proxy".into()), Yaml::String(ANTI_DPI_PROXY.into()));
        }
    }
    let mut hop = json!({ "name": ANTI_DPI_PROXY, "type": "socks5", "server": "127.0.0.1", "port": port, "udp": true });
    if !opts.local_password.is_empty() {
        hop["username"] = json!(LOCAL_USER);
        hop["password"] = json!(opts.local_password);
    }
    proxies.push(serde_yaml_ng::to_value(hop).expect("json to yaml"));
}

fn names_in(doc: &Mapping) -> HashSet<String> {
    ["proxies", "proxy-groups"]
        .iter()
        .filter_map(|k| doc.get(*k).and_then(|v| v.as_sequence()))
        .flatten()
        .filter_map(|p| p.get("name").and_then(|n| n.as_str()).map(String::from))
        .collect()
}

/// [`main_group`] for a raw Clash config; `GLOBAL` if it can't be read.
pub fn main_group_of(raw: &str) -> String {
    match read_yaml(raw) {
        Ok(Yaml::Mapping(d)) => main_group(&d),
        _ => "GLOBAL".into(),
    }
}

/// The group that plays the role of our `Proxy`: one named so, else the first `select`.
pub fn main_group(doc: &Mapping) -> String {
    let groups = match doc.get("proxy-groups") {
        Some(Yaml::Sequence(g)) => g.clone(),
        _ => return "GLOBAL".into(),
    };
    let name_of = |g: &Yaml| g.get("name").and_then(|n| n.as_str()).map(String::from);
    let is_select = |g: &Yaml| g.get("type").and_then(|t| t.as_str()) == Some("select");
    groups
        .iter()
        .find(|g| name_of(g).as_deref() == Some(PROXY))
        .or_else(|| groups.iter().find(|g| is_select(g)))
        .and_then(name_of)
        .unwrap_or_else(|| "GLOBAL".into())
}

#[cfg(test)]
mod tests {
    #[test]
    fn specific_targets_in_imported_clash_use_only_safe_inline_servers() {
        let body = r#"
proxies:
  - {name: Chosen, type: socks5, server: a.example, port: 1080}
  - {name: 'With, comma', type: socks5, server: b.example, port: 1080}
  - {name: Duplicate, type: socks5, server: c.example, port: 1080}
  - {name: Duplicate, type: socks5, server: d.example, port: 1080}
proxy-providers:
  Remote: {type: http, url: 'https://example.test/servers'}
proxy-groups:
  - {name: Main, type: select, proxies: [Chosen, DIRECT]}
rules:
  - MATCH,Main
"#;
        let mut opts = RuntimeOptions { rule_profile: "imported".into(), ..Default::default() };
        let choices = clash_server_targets(body, &opts).unwrap();
        assert_eq!(choices.len(), 1);
        let (id, name) = choices.into_iter().next().unwrap();
        assert_eq!(name, "Chosen");
        let token = format!("{id}/{name}");
        let body = body.replace("rules:\n", &format!("  - {{name: '{token}', type: select, proxies: [DIRECT]}}\nrules:\n"));
        let legacy: Rule = serde_json::from_value(json!({
            "kind": "domain", "value": "legacy.example", "target": token,
        })).unwrap();
        assert!(serde_json::to_value(&legacy).unwrap().get("server").is_none());
        let specific = Rule {
            kind: RuleKind::Domain, value: "site.example".into(), target: PROXY.into(), server: Some(token.clone()), disabled: false, note: None, group: None,
        };
        assert_eq!(serde_json::to_value(&specific).unwrap()["target"], PROXY);
        opts.custom_rules = vec![legacy, specific];

        let written = merge_clash(&body, &opts).unwrap();
        assert!(written.contains("DOMAIN,site.example,Chosen"));
        assert!(written.contains(&format!("DOMAIN,legacy.example,{token}")));
        let renamed = body.replace("{name: Chosen,", "{name: Renamed,").replace("[Chosen, DIRECT]", "[Renamed, DIRECT]");
        assert!(merge_clash(&renamed, &opts).unwrap().contains("DOMAIN,site.example,Renamed"));
        let changed = body.replace("server: a.example", "server: replacement.example");
        assert!(merge_clash(&changed, &opts).unwrap().contains("DOMAIN,site.example,Main"));
        let ambiguous = body.replace("proxy-providers:", "  - {name: Alias, type: socks5, server: a.example, port: 1080}\nproxy-providers:");
        assert!(merge_clash(&ambiguous, &opts).unwrap().contains("DOMAIN,site.example,Main"));
        opts.apply_rules_to_clash_profiles = false;
        assert!(!merge_clash(&body, &opts).unwrap().contains("site.example"));
    }

    #[test]
    fn anti_dpi_dials_every_server_through_the_local_xray() {
        let mut o = RuntimeOptions { anti_dpi: true, anti_dpi_port: Some(17100), local_password: "pw".into(), ..Default::default() };
        let raw = "proxies:\n  - {name: A, type: trojan, server: a.example, port: 443, password: x}\n  - {name: B, type: socks5, server: 127.0.0.1, port: 17001, username: kova, password: pw}\n  - {name: D, type: trojan, server: 127.0.0.1, port: 8443, password: x}\n  - {name: C, type: trojan, server: c.example, port: 443, password: x, dialer-proxy: A}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [A, B, C]}\nrules:\n  - MATCH,Sel\n";
        let doc: Mapping = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        let proxies = doc["proxies"].as_sequence().unwrap();
        let by = |n: &str| proxies.iter().find(|p| p["name"].as_str() == Some(n)).unwrap().clone();
        assert_eq!(by("A")["dialer-proxy"].as_str(), Some(ANTI_DPI_PROXY));
        assert!(by("B").get("dialer-proxy").is_none(), "a local hop stays direct");
        assert_eq!(by("D")["dialer-proxy"].as_str(), Some(ANTI_DPI_PROXY), "a real server on this computer is still a server");
        assert_eq!(by("C")["dialer-proxy"].as_str(), Some("A"), "the profile's own chain is kept");
        let hop = by(ANTI_DPI_PROXY);
        assert_eq!((hop["port"].as_u64(), hop["username"].as_str()), (Some(17100), Some(LOCAL_USER)));
        // Servers from provider files get it through Mihomo's override.
        let with_provider = "proxy-providers:
  sub:
    type: http
    url: https://sub.example.com/p
    path: ./p.yaml
proxy-groups:
  - {name: Sel, type: select, use: [sub]}
rules:
  - MATCH,Sel
";
        let doc: Mapping = serde_yaml_ng::from_str(&merge_clash(with_provider, &o).unwrap()).unwrap();
        assert_eq!(doc["proxy-providers"]["sub"]["override"]["dialer-proxy"].as_str(), Some(ANTI_DPI_PROXY));
        assert!(doc["proxies"].as_sequence().unwrap().iter().any(|p| p["name"].as_str() == Some(ANTI_DPI_PROXY)));
        // Off: nothing changes.
        o.anti_dpi_port = None;
        let doc: Mapping = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        assert!(doc["proxies"].as_sequence().unwrap().iter().all(|p| p["name"].as_str() != Some(ANTI_DPI_PROXY)));
    }

    #[test]
    fn a_reload_may_only_change_servers_groups_and_rules() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let make = |o: &RuntimeOptions| from_nodes(&nodes, &p, &Bridges::new(), o);
        let o = opts();
        let old = make(&o);
        let mut rules = o.clone();
        rules.custom_rules = vec![Rule::new(RuleKind::DomainSuffix, "example.com", "REJECT")];
        rules.mode = Mode::Global;
        assert!(only_routing_differs(&old, &make(&rules), false));
        // A preset also changes which resolver answers for its names.
        let mut preset = o.clone();
        preset.presets = vec![Preset::DirectCn];
        assert!(!only_routing_differs(&old, &make(&preset), false));
        assert!(only_routing_differs(&old, &make(&preset), true));
        for change in [
            RuntimeOptions { mixed_port: 7001, ..o.clone() },
            RuntimeOptions { tun: TunOptions { enabled: true, ..o.tun.clone() }, ..o.clone() },
            RuntimeOptions { tun_exclude: vec!["203.0.113.1/32".into()], ..o.clone() },
            RuntimeOptions { sniff: !o.sniff, ..o.clone() },
            RuntimeOptions { dns: DnsOptions { fake_ip: !o.dns.fake_ip, ..o.dns.clone() }, ..o.clone() },
        ] {
            assert!(!only_routing_differs(&old, &make(&change), true));
        }
    }

    #[test]
    fn a_changed_or_removed_server_is_not_kept() {
        let a = "  - {name: A, type: socks5, server: a.example, port: 1}\n";
        let b = "  - {name: B, type: socks5, server: b.example, port: 1}\n";
        let b2 = "  - {name: B, type: socks5, server: b2.example, port: 1}\n";
        let via_b = "  - {name: C, type: socks5, server: c.example, port: 1, dialer-proxy: B}\n";
        let via_c = "  - {name: D, type: socks5, server: d.example, port: 1, dialer-proxy: C}\n";
        let via_group = "  - {name: G, type: socks5, server: g.example, port: 1, dialer-proxy: Sel}\n";
        let config = |list: &[&str], rule: &str| format!("proxies:\n{}rules:\n  - {rule}\n", list.concat());
        let kept = |old: &str, new: &str| {
            let mut k: Vec<String> = unchanged_servers(old, &[], new, &[])?.into_iter().collect();
            k.sort();
            Some(k)
        };
        // Only the rules and the order changed: nothing to close.
        assert_eq!(kept(&config(&[a, b], "MATCH,A"), &config(&[b, a], "MATCH,DIRECT")), None);
        assert_eq!(kept(&config(&[a, b], "MATCH,A"), &config(&[a], "MATCH,A")), Some(vec!["A".into()]));
        // C goes through B, and D through C.
        assert_eq!(kept(&config(&[a, b, via_b, via_c], "MATCH,A"), &config(&[a, b2, via_b, via_c], "MATCH,A")), Some(vec!["A".into()]));
        assert_eq!(kept(&config(&[a, b, via_group], "MATCH,A"), &config(&[a, b2, via_group], "MATCH,A")), Some(vec!["A".into()]));

        // The same for a provider's servers, whose lists are files.
        let with = |extra: &str| format!("proxy-providers:\n  P: {{type: file, path: ./providers/kova-0000000000000001.yaml{extra}}}\n");
        let list = |servers: &[&str]| vec![("providers/kova-0000000000000001.yaml".to_string(), format!("proxies:\n{}", servers.concat()))];
        assert_eq!(unchanged_servers(&with(""), &list(&[a, b]), &with(""), &list(&[a, b])), None);
        assert_eq!(unchanged_servers(&with(""), &list(&[a, b]), &with(""), &list(&[a, b2])), Some(HashSet::from(["A".to_string()])));
        // The provider's own settings change how all its servers are reached.
        assert_eq!(unchanged_servers(&with(""), &list(&[a]), &with(", override: {udp: false}"), &list(&[a])), Some(HashSet::new()));
        // Names rewritten by the provider can't be followed: none of its servers is
        // vouched for once its list changes; the config's own still are.
        let renamed = format!("proxies:\n{a}{}", with(", override: {additional-prefix: x}"));
        assert_eq!(unchanged_servers(&renamed, &list(&[b]), &format!("{renamed}rules:\n  - MATCH,A\n"), &list(&[b])), None);
        assert_eq!(unchanged_servers(&renamed, &list(&[b]), &renamed, &list(&[b2])), Some(HashSet::from(["A".to_string()])));

        // A relay chains servers a connection doesn't name: with one, none is kept.
        let relay = format!("{}proxy-groups:\n  - {{name: R, type: relay, proxies: [A, B]}}\n", config(&[a, b], "MATCH,R"));
        let plain = config(&[a, b], "MATCH,DIRECT");
        assert_eq!(kept(&relay, &plain), Some(Vec::new()));
        assert_eq!(kept(&plain, &relay), Some(Vec::new()));
        assert_eq!(kept(&relay, &relay), None);
    }

    #[test]
    fn a_group_changed_when_what_it_may_choose_did() {
        let config = |groups: &str| format!("proxy-groups:\n{groups}rules:\n  - MATCH,A\n");
        let a = "  - {name: A, type: select, proxies: [S, DIRECT]}\n";
        let b = "  - {name: B, type: url-test, proxies: [S], url: u, interval: 300, tolerance: 50}\n";
        let both = config(&format!("{a}{b}"));
        let changed = |new: &str| changed_groups(&both, new);
        assert!(changed(&both).is_empty());
        assert!(changed(&config(&format!("{b}{a}"))).is_empty(), "only the order of the groups");
        // Measured otherwise: it chooses among the same.
        assert!(changed(&config(&format!("{a}{}", b.replace("url: u, interval: 300, tolerance: 50", "url: v, interval: 60, tolerance: 200, lazy: true")))).is_empty());
        for other in [a.replace("[S, DIRECT]", "[DIRECT, S]"), a.replace("[S, DIRECT]", "[S]"), a.replace("select", "fallback"), a.replace("]}", "], use: [P]}"), a.replace("]}", "], filter: HK}"), String::new()] {
            assert_eq!(changed(&config(&format!("{other}{b}"))), HashSet::from(["A".to_string()]), "{other}");
        }
        assert_eq!(changed("rules: []\n"), HashSet::from(["A".to_string(), "B".to_string()]));
    }

    #[test]
    fn rule_changes_are_those_of_rules_sub_rules_and_rule_providers() {
        let base = "proxies: []\nrules:\n  - MATCH,DIRECT\n";
        assert_eq!(rule_changes(base, "proxies:\n  - {name: A, type: direct}\nrules:\n  - MATCH,DIRECT\n"), None);
        let rules = "rules:\n  - IP-CIDR,10.0.0.0/8,DIRECT,no-resolve\n  - GEOIP,RU,DIRECT\n  - IP-CIDR,1.0.0.0/8,DIRECT,no-resolve\n  - IP-CIDR,1.0.0.0/8,REJECT\n  - MATCH,DIRECT\n";
        assert_eq!(rule_changes(base, rules).unwrap(), RuleChanges { no_resolve: HashSet::from(["10.0.0.0/8".into()]), ..Default::default() });
        let with = |url: &str, sub: &str| format!("{base}sub-rules:\n  s:\n    - MATCH,{sub}\nrule-providers:\n  same: {{type: http, url: u}}\n  other: {{type: http, url: {url}}}\n");
        let changed = rule_changes(&with("a", "DIRECT"), &with("b", "DIRECT")).unwrap();
        assert_eq!((changed.sub_rules, changed.providers), (false, HashSet::from(["other".to_string()])));
        assert!(rule_changes(&with("a", "DIRECT"), &with("a", "REJECT")).unwrap().sub_rules);
    }

    #[test]
    fn the_service_config_has_no_keys_hidden_behind_merges() {
        let raw = "x-a: &a\n  external-ui: C:/Windows\n  external-controller-pipe: pipe\nx-b: &b {external-doh-server: /dns, <<: *a}\n<<: *b\nexternal-controller: 127.0.0.1:19097\nsecret: 0123456789abcdef0123456789abcdef\nntp:\n  <<: {enable: true, write-to-system: true}\n";
        let out = sanitize_for_service(raw).unwrap();
        let doc: Mapping = serde_yaml_ng::from_str(&out).unwrap();
        assert!(!has_merge_key(&Yaml::Mapping(doc.clone())), "{out}");
        for k in SERVICE_STRIP {
            assert!(!doc.contains_key(*k), "{k}: {out}");
        }
        assert_eq!(doc["ntp"]["write-to-system"].as_bool(), Some(false));
        // A merge that can't be resolved refuses the config.
        let bad = "<<: nonsense\nexternal-controller: 127.0.0.1:19097\nsecret: 0123456789abcdef0123456789abcdef\n";
        assert!(sanitize_for_service(bad).is_err());
    }

    /// Mihomo ignores a tag it doesn't know and applies what is under it, so a tagged key
    /// or section would get past the checks: every shape of one refuses the config.
    #[test]
    fn yaml_tags_do_not_hide_anything_from_the_checks() {
        let head = "secret: 0123456789abcdef0123
external-controller: 127.0.0.1:19097
proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
rules:
  - MATCH,Sel
";
        let provider = "{type: http, behavior: domain, url: 'https://e.example/s', path: ./GeoSite.dat}";
        let listener = "{name: o, type: mixed, port: 7000, listen: 0.0.0.0}";
        let cases = [
            ("a tagged controller key", "!x external-controller-pipe: \\\\.\\pipe\\evil\n".to_string()),
            ("a tagged stripped key", "!x external-ui: C:/\n".into()),
            ("a tagged ntp value", "ntp: !x {enable: true, write-to-system: true}\n".into()),
            ("a tagged ntp key", "ntp: {enable: true, !x write-to-system: true}\n".into()),
            ("a tagged listeners key", format!("!x listeners: [{listener}]\n")),
            ("tagged listeners", format!("listeners: !x [{listener}]\n")),
            ("a tagged listener", format!("listeners: [!x {listener}]\n")),
            ("a tagged login list", "listeners: [{name: o, type: mixed, port: 7000, users: !x []}]\n".into()),
            ("tagged tunnels", "tunnels: !x ['tcp,0.0.0.0:6553,1.1.1.1:53,DIRECT']\n".into()),
            ("tagged dns", "dns: !x {enable: true, listen: 0.0.0.0:53}\n".into()),
            ("tagged rule providers", format!("rule-providers: !x {{r: {provider}}}\n")),
            ("a tagged rule providers key", format!("!x rule-providers: {{r: {provider}}}\n")),
            ("tagged proxy providers", format!("proxy-providers: !x {{p: {provider}}}\n")),
            ("a tagged provider", format!("proxy-providers: {{p: !x {provider}}}\n")),
            ("a tagged provider path", "rule-providers: {r: {type: file, !x path: ./GeoSite.dat}}\n".into()),
            ("a tagged scalar", "global-ua: !x ua\n".into()),
            ("the non-specific tag", "! external-controller-unix: kova.sock\n".into()),
            ("a tag next to the plain key", "external-ui: a\n!x external-ui: b\n".into()),
            ("an anchored tag", "x-a: &a !x {enable: true, write-to-system: true}\nntp: *a\n".into()),
            ("a tagged key merged in", "x-a: &a {!x external-controller-pipe: p}\n<<: *a\n".into()),
            ("a merge key inside a tag", "ntp: !x {<<: {write-to-system: true}}\n".into()),
            ("a tagged merge key", "!x <<: {external-controller-pipe: p}\n".into()),
            ("a tag handle of the document's own", String::new()),
        ];
        for (what, extra) in cases {
            let raw = if extra.is_empty() { format!("%TAG !! !x\n---\n{head}!!str external-controller-pipe: p\n") } else { format!("{head}{extra}") };
            assert!(sanitize_for_service(&raw).is_err(), "{what}: the service took it");
            assert!(merge_clash(&raw, &opts()).is_err(), "{what}: the profile was merged");
            assert!(localize_providers(&raw, &[]).is_err(), "{what}: the providers were localized");
            assert!(http_providers(&raw).is_empty(), "{what}");
        }
        // A tag that holds a whole document.
        assert!(sanitize_for_service("!x {secret: 0123456789abcdef0123, external-controller: '127.0.0.1:1', external-ui: a}").is_err());
        // The standard tags are not kept: such a key is its plain name and is checked.
        let standard = format!("{head}!!str external-controller-pipe: p\n!<str> external-ui: a\nntp: !!map {{write-to-system: true}}\n");
        for out in [sanitize_for_service(&standard).unwrap(), merge_clash(&standard, &opts()).unwrap()] {
            assert!(!out.contains('!') && !out.contains("external-controller-pipe") && !out.contains("external-ui"), "{out}");
        }
        assert!(sanitize_for_service(&standard).unwrap().contains("write-to-system: false"));
        // A `!` inside a text is not a tag.
        assert!(merge_clash(&format!("{head}global-ua: '!x ua'\n"), &opts()).is_ok());
        // A server list with a tag vouches for none of its servers.
        let config = "proxy-providers:\n  P: {type: file, path: ./providers/kova-0000000000000001.yaml}\n";
        let list = |s: &str| vec![("providers/kova-0000000000000001.yaml".to_string(), s.to_string())];
        let was = list("proxies:\n  - {name: A, type: socks5, server: a, port: 1}\n");
        let tagged = list("proxies:\n  - {name: A, type: socks5, server: a, port: 1, !x dialer-proxy: B}\n");
        assert_eq!(unchanged_servers(config, &was, config, &tagged), Some(HashSet::new()));
    }

    #[test]
    fn a_direct_only_config_leads_to_no_server_and_keeps_the_inbounds() {
        let running = "mixed-port: 7890
mode: rule
external-controller: 127.0.0.1:19097
secret: 0123456789abcdef0123456789abcdef
proxies:
  - {name: S, type: socks5, server: s.example, port: 1}
proxy-providers:
  P: {type: http, url: 'https://e.example/p'}
proxy-groups:
  - {name: Auto, type: url-test, proxies: [S], url: 'http://t.example', interval: 300}
rule-providers:
  remote: {type: http, behavior: ipcidr, url: 'https://e.example/r', proxy: Auto}
  classic: {Type: HTTP, behavior: classical, url: 'https://e.example/c'}
  local: {type: inline, behavior: domain, payload: [a.example]}
sub-rules:
  s: ['MATCH,Auto']
listeners:
  - {name: l, type: mixed, port: 7000, listen: 127.0.0.1, Proxy: Auto, rule: s}
tunnels:
  - tcp/udp,127.0.0.1:6553,1.1.1.1:53,Auto
  - {network: [tcp], address: '127.0.0.1:6554', target: 'example.com:80', proxy: S}
ntp: {enable: true, server: clock.invalid, dialer-proxy: Auto}
tun: {enable: false}
dns:
  enable: true
  listen: 127.0.0.1:1053
  nameserver: ['https://1.1.1.1/dns-query#Auto&h3=true', 'tls://8.8.4.4#S', 9.9.9.9]
  fallback: ['https://dns.google/dns-query#Auto']
  nameserver-policy: {'rule-set:remote': 'tls://1.1.1.1#Auto', '+.a.example': ['8.8.8.8#S']}
rules:
  - DOMAIN,a.example,Auto
  - MATCH,Auto
";
        let out = direct_only(running).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&out).unwrap();
        for k in ["proxies", "proxy-providers", "proxy-groups", "sub-rules"] {
            assert!(doc.get(k).is_none(), "{k}: {out}");
        }
        assert_eq!(doc["rules"], serde_yaml_ng::from_str::<Value>("['MATCH,DIRECT']").unwrap());
        assert_eq!(doc["mode"], "direct");
        assert!(!out.contains("Auto") && !out.contains("e.example") && !out.contains("#S"), "{out}");
        assert_eq!(doc["rule-providers"]["remote"], serde_yaml_ng::from_str::<Value>("{type: inline, behavior: ipcidr, payload: [192.0.2.1/32]}").unwrap());
        assert_eq!(doc["rule-providers"]["classic"]["type"], "inline");
        assert_eq!(doc["rule-providers"]["local"]["payload"][0], "a.example");
        assert_eq!(doc["listeners"][0], serde_yaml_ng::from_str::<Value>("{name: l, type: mixed, port: 7000, listen: 127.0.0.1}").unwrap());
        assert_eq!(doc["tunnels"][0], "tcp/udp,127.0.0.1:6553,1.1.1.1:53");
        assert!(doc["tunnels"][1].get("proxy").is_none() && doc["ntp"].get("dialer-proxy").is_none());
        assert_eq!(doc["dns"]["nameserver"][0], "https://1.1.1.1/dns-query#h3=true");
        assert_eq!(doc["dns"]["nameserver"][1], "tls://8.8.4.4");
        assert_eq!(doc["dns"]["nameserver-policy"]["rule-set:remote"], "tls://1.1.1.1");
        // What the core listens on, and its controller, stay: loading it keeps connections.
        let was: Value = serde_yaml_ng::from_str(running).unwrap();
        for k in ["mixed-port", "tun", "external-controller", "secret"] {
            assert_eq!(doc[k], was[k], "{k}");
        }
        assert_eq!(doc["dns"]["listen"], "127.0.0.1:1053");
        // Nothing else may differ from a config Kova itself made.
        let made = from_nodes(&[parse_link("trojan://pw@b.example:443#TR").unwrap()], &plan(&[parse_link("trojan://pw@b.example:443#TR").unwrap()], CorePreference::Auto), &Bridges::new(), &opts());
        assert!(only_routing_differs(&made, &direct_only(&made).unwrap().replace("mode: direct", "mode: rule"), false), "{}", direct_only(&made).unwrap());
    }

    #[test]
    fn rules_can_send_sites_through_a_country() {
        let o = RuntimeOptions {
            custom_rules: vec![
                Rule::new(RuleKind::Geosite, "category-ai-!cn", "country:US"),
                Rule::new(RuleKind::DomainSuffix, "netflix.com", "country:JP"),
            ],
            ..Default::default()
        };
        let raw = "proxies:\n  - {name: \"🇺🇸 New York\", type: trojan, server: a, port: 443, password: x}\n  - {name: US-2 Dallas, type: trojan, server: b, port: 443, password: x}\n  - {name: US-3 Direct, type: direct, server: fake.example}\n  - {name: \"🇩🇪 Frankfurt\", type: trojan, server: c, port: 443, password: x}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [\"🇺🇸 New York\", US-2 Dallas, \"🇩🇪 Frankfurt\"]}\nrules:\n  - MATCH,Sel\n";
        let doc: Mapping = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        let us = country_group("US");
        let group = doc["proxy-groups"].as_sequence().unwrap().iter().find(|g| g["name"].as_str() == Some(us.as_str())).expect("a US group");
        assert_eq!(group["proxies"].as_sequence().unwrap().len(), 2);
        let rules: Vec<&str> = doc["rules"].as_sequence().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        assert!(rules.contains(&format!("GEOSITE,category-ai-!cn,{us}").as_str()), "{rules:?}");
        // No server in Japan: the rule goes through the main group instead.
        assert!(rules.contains(&"DOMAIN-SUFFIX,netflix.com,Sel"), "{rules:?}");
    }

    #[test]
    fn countries_from_server_names() {
        use crate::options::country_of;
        for (name, code) in [("🇳🇱 Amsterdam", Some("NL")), ("NL-01", Some("NL")), ("DE Frankfurt", Some("DE")), ("Германия 2", Some("DE")), ("United States", Some("US")), ("Fast node", None), ("Auto", None), ("Lausanne", None), ("Jerusalem", None), ("Fast USA-1", Some("US"))] {
            assert_eq!(country_of(name).as_deref(), code, "{name}");
        }
        assert_eq!(country_group("US"), "US · fastest");
    }

    #[test]
    fn addressless_wireguard_is_skipped_in_the_running_clash_profile() {
        let raw = r#"proxies:
  - {name: W, type: wireguard, server: w.example, port: 443, private-key: p, public-key: q}
  - {name: Good, type: trojan, server: b.example, port: 443, password: pw}
  - {name: Chained, type: socks5, server: c.example, port: 1080, dialer-proxy: W}
  - {name: V6, type: wireguard, server: v.example, port: 443, ipv6: 'fd00::2', private-key: p, public-key: q}
proxy-groups:
  - {name: Main, type: select, proxies: [W, Good]}
  - {name: Alone, type: select, proxies: [W]}
  - {name: Mixed, type: select, proxies: [W, DIRECT]}
rules:
  - DOMAIN,W,Good
  - DOMAIN,blocked.example,W
  - SUB-RULE,(NETWORK,TCP),W
  - MATCH,Main
sub-rules:
  W: ['IP-CIDR,192.0.2.0/24,W,no-resolve']
"#;
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &opts()).unwrap()).unwrap();
        assert_eq!(doc["proxies"].as_array().unwrap().len(), 3);
        assert_eq!(doc["proxies"][0]["name"], "Good");
        assert_eq!(doc["proxies"][1]["dialer-proxy"], "REJECT");
        assert_eq!(doc["proxies"][2]["ipv6"], "fd00::2");
        assert_eq!(doc["proxy-groups"][0]["proxies"], json!(["Good"]));
        assert_eq!(doc["proxy-groups"][1]["proxies"], json!(["REJECT"]));
        assert_eq!(doc["proxy-groups"][2]["proxies"], json!(["REJECT", "DIRECT"]));
        let rules = doc["rules"].as_array().unwrap();
        for expected in ["DOMAIN,W,Good", "DOMAIN,blocked.example,REJECT", "SUB-RULE,(NETWORK,TCP),W", "MATCH,Main"] {
            assert!(rules.contains(&json!(expected)));
        }
        assert_eq!(doc["sub-rules"]["W"][0], "IP-CIDR,192.0.2.0/24,REJECT,no-resolve");
        assert!(!clash_server_targets(raw, &opts()).unwrap().values().any(|n| n == "W"));
        for extra in ["", ", {name: D, type: direct}"] {
            let only = format!("proxies: [{{name: W, type: wireguard, server: w.example, port: 443}}{extra}]");
            assert!(merge_clash(&only, &opts()).is_err());
        }
    }

    #[test]
    fn hiding_a_server_rewrites_policies_but_keeps_rule_values() {
        let raw = r#"proxies:
  - {name: RU, type: trojan, server: r.example, port: 443, password: x}
  - {name: DE, type: trojan, server: d.example, port: 443, password: x}
proxy-groups: [{name: Main, type: select, proxies: [RU, DE]}]
rules:
  - GEOIP,RU,DIRECT
  - GEOIP,RU,RU,no-resolve
  - AND,((GEOIP,RU),(NETWORK,UDP)),RU
  - SUB-RULE,(NETWORK,TCP),RU
  - 'DOMAIN-REGEX,^a{1,3}\.example$,RU'
  - 'PROCESS-NAME-REGEX,^(RU,x|b)$,DIRECT'
  - 'AND,((DOMAIN-REGEX,^\(a),(NETWORK,UDP)),RU'
  - MATCH,RU
sub-rules:
  RU: ['DOMAIN,x.example,RU']
"#;
        let opts = RuntimeOptions { hidden_countries: vec!["RU".into()], ..Default::default() };
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &opts).unwrap()).unwrap();
        let rules = doc["rules"].as_array().unwrap();
        for expected in ["GEOIP,RU,DIRECT", "GEOIP,RU,Main,no-resolve", "AND,((GEOIP,RU),(NETWORK,UDP)),Main", "SUB-RULE,(NETWORK,TCP),RU",
            r"DOMAIN-REGEX,^a{1,3}\.example$,Main", "PROCESS-NAME-REGEX,^(RU,x|b)$,DIRECT", r"AND,((DOMAIN-REGEX,^\(a),(NETWORK,UDP)),Main", "MATCH,Main"] {
            assert!(rules.contains(&json!(expected)), "{rules:?}");
        }
        assert_eq!(doc["sub-rules"]["RU"][0], "DOMAIN,x.example,Main");
    }

    #[test]
    fn hidden_countries_leave_the_profile() {
        let mut o = RuntimeOptions { hidden_countries: vec!["RU".into()], ..Default::default() };
        let raw = "proxies:\n  - {name: \"🇷🇺 Moscow\", type: trojan, server: a, port: 443, password: x}\n  - {name: RU-2, type: trojan, server: b, port: 443, password: x}\n  - {name: \"🇩🇪 Frankfurt\", type: trojan, server: c, port: 443, password: x}\n\
proxy-providers:\n  sub: {type: http, url: \"https://sub.example.com/p\", path: ./p.yaml, exclude-filter: Expired}\n\
proxy-groups:\n  - {name: Sel, type: select, proxies: [Auto, \"🇷🇺 Moscow\", \"🇩🇪 Frankfurt\"]}\n  - {name: Auto, type: url-test, proxies: [\"🇷🇺 Moscow\", RU-2]}\n  - {name: Mixed, type: select, proxies: [RU-2], use: [sub]}\nrules:\n  - DOMAIN-SUFFIX,bank.example,RU-2\n  - MATCH,Sel\n";
        let doc: Mapping = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        let names: Vec<&str> = doc["proxies"].as_sequence().unwrap().iter().filter_map(|p| p["name"].as_str()).collect();
        assert_eq!(names, ["🇩🇪 Frankfurt"]);
        let rules: Vec<&str> = doc["rules"].as_sequence().unwrap().iter().filter_map(|r| r.as_str()).collect();
        assert!(rules.contains(&"DOMAIN-SUFFIX,bank.example,Sel"), "a rule naming a hidden server uses the main group: {rules:?}");
        let group = |n: &str| -> Vec<String> {
            let g = doc["proxy-groups"].as_sequence().unwrap().iter().find(|g| g["name"].as_str() == Some(n)).unwrap();
            g["proxies"].as_sequence().unwrap().iter().map(|m| m.as_str().unwrap().to_string()).collect()
        };
        assert_eq!(group("Sel"), ["Auto", "🇩🇪 Frankfurt"]);
        assert_eq!(group("Auto"), ["REJECT"], "an emptied group doesn't go around the proxy");
        assert!(group("Mixed").is_empty(), "a group with a provider still has its servers");
        let filter = doc["proxy-providers"]["sub"]["exclude-filter"].as_str().unwrap();
        assert!(filter.starts_with("Expired`🇷🇺|"), "{filter}");
        assert!(filter.contains("(?i:russia|россия)"), "{filter}");

        // Every server in a hidden country: none is hidden.
        o.hidden_countries = vec!["RU".into(), "DE".into()];
        let only = "proxies:\n  - {name: RU-1, type: trojan, server: a, port: 443, password: x}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [RU-1]}\nrules:\n  - MATCH,Sel\n";
        let doc: Mapping = serde_yaml_ng::from_str(&merge_clash(only, &o).unwrap()).unwrap();
        assert_eq!(doc["proxies"].as_sequence().unwrap().len(), 1);
    }

    #[test]
    fn hidden_protocols_leave_the_profile() {
        let o = RuntimeOptions { hidden_protocols: vec!["Shadowsocks".into(), "VMess".into()], ..Default::default() };
        let raw = "proxies:\n  - {name: A, type: vless, server: a, port: 443, uuid: 11111111-1111-1111-1111-111111111111}\n  - {name: B, type: ss, server: b, port: 443, cipher: aes-128-gcm, password: x}\n  - {name: C, type: vmess, server: c, port: 443, uuid: 11111111-1111-1111-1111-111111111111, alterId: 0, cipher: auto}\n\
proxy-providers:\n  sub: {type: http, url: \"https://sub.example.com/p\", path: ./p.yaml, exclude-type: http}\n  other: {type: http, url: \"https://sub.example.com/q\", path: ./q.yaml}\n\
proxy-groups:\n  - {name: Sel, type: select, proxies: [A, B, C]}\nrules:\n  - DOMAIN-SUFFIX,bank.example,B\n  - MATCH,Sel\n";
        let doc: Mapping = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        let names: Vec<&str> = doc["proxies"].as_sequence().unwrap().iter().filter_map(|p| p["name"].as_str()).collect();
        assert_eq!(names, ["A"]);
        let rules: Vec<&str> = doc["rules"].as_sequence().unwrap().iter().filter_map(|r| r.as_str()).collect();
        assert!(rules.contains(&"DOMAIN-SUFFIX,bank.example,Sel"), "{rules:?}");
        assert_eq!(doc["proxy-providers"]["sub"]["exclude-type"].as_str(), Some("http|ss|vmess"));
        assert_eq!(doc["proxy-providers"]["other"]["exclude-type"].as_str(), Some("ss|vmess"));
        assert!(doc["proxy-providers"]["other"].get("exclude-filter").is_none(), "no country hidden, no name filter");
        assert_eq!(clash_type_label("hy2"), "Hysteria2");
    }

    #[test]
    fn reality_offers_the_post_quantum_key_share() {
        let raw = "proxies:\n  - {name: A, type: vless, server: a, port: 443, uuid: 11111111-1111-1111-1111-111111111111, client-fingerprint: firefox, reality-opts: {public-key: k}}\n  - {name: B, type: vless, server: b, port: 443, uuid: 11111111-1111-1111-1111-111111111111, reality-opts: {public-key: k, support-x25519mlkem768: false}}\n  - {name: C, type: vless, server: c, port: 443, uuid: 11111111-1111-1111-1111-111111111111, tls: true, client-fingerprint: firefox}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [A, B, C]}\nrules:\n  - MATCH,Sel\n";
        let doc: Mapping = serde_yaml_ng::from_str(&merge_clash(raw, &RuntimeOptions::default()).unwrap()).unwrap();
        for i in 0..2 {
            assert_eq!(doc["proxies"][i]["reality-opts"][crate::clash::REALITY_MLKEM].as_bool(), Some(true));
            assert_eq!(doc["proxies"][i]["client-fingerprint"].as_str(), Some("chrome"));
        }
        assert_eq!(doc["proxies"][2]["client-fingerprint"].as_str(), Some("firefox"), "plain TLS keeps its own");
        let node = parse_link("vless://11111111-1111-1111-1111-111111111111@a.example:443?security=reality&pbk=k&sid=ab&sni=www.example.com&fp=firefox#R").unwrap();
        let nodes = vec![node];
        let yaml = from_nodes(&nodes, &plan(&nodes, CorePreference::Auto), &Bridges::new(), &opts());
        assert!(yaml.contains("support-x25519mlkem768: true"), "{yaml}");
        assert!(yaml.contains("client-fingerprint: \"chrome\"") && !yaml.contains("firefox"), "{yaml}");
    }

    #[test]
    fn an_xray_entry_that_is_not_an_object_is_in_no_group() {
        let bad = Node {
            name: "BAD".into(),
            server: "203.0.113.1".into(),
            port: 443,
            protocol: crate::model::Protocol::XrayOutbound { kind: "masque".into(), raw: serde_json::json!("masque") },
            transport: crate::model::Transport::Tcp,
            tls: None,
            udp: true,
            mux: None,
        };
        let nodes = vec![bad, parse_link("trojan://pw@b.example:443#TR").unwrap()];
        for pref in [CorePreference::Auto, CorePreference::Mihomo] {
            let p = plan(&nodes, pref);
            assert_eq!(p.dropped.len(), 1, "{pref:?}");
            let yaml = from_nodes(&nodes, &p, &Bridges::new(), &opts());
            assert!(!yaml.contains("BAD") && yaml.contains("TR"), "{pref:?}: {yaml}");
        }
    }

    #[test]
    fn torrent_clients_are_routed_in_both_kinds_of_profile() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let raw = "proxies:\n  - {name: A, type: trojan, server: a, port: 443, password: x}\nproxy-groups:\n  - {name: Media, type: select, proxies: [A]}\nrules:\n  - MATCH,Media\n";
        for (route, target, merged_target) in [(Some(crate::options::TorrentRoute::Proxy), "Proxy", "Media"), (Some(crate::options::TorrentRoute::Direct), "DIRECT", "DIRECT"), (Some(crate::options::TorrentRoute::Block), "REJECT", "REJECT"), (None, "", "")] {
            let mut o = opts();
            o.presets.clear();
            o.torrent = route;
            let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
            let rules: Vec<&str> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
            let merged: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
            let merged: Vec<&str> = merged["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
            if route.is_none() {
                assert!(!rules.iter().chain(&merged).any(|r| r.starts_with("PROCESS-NAME")), "{rules:?}");
                continue;
            }
            assert!(rules.contains(&format!("PROCESS-NAME,qbittorrent.exe,{target}").as_str()), "{rules:?}");
            assert!(rules.contains(&format!("PROCESS-NAME,transmission-gtk,{target}").as_str()), "{rules:?}");
            assert!(merged.contains(&format!("PROCESS-NAME,qbittorrent.exe,{merged_target}").as_str()), "{merged:?}");
            let n = rules.iter().filter(|r| r.starts_with("PROCESS-NAME")).count();
            assert_eq!(n, crate::options::TORRENT_CLIENTS.len());
        }
    }

    #[test]
    fn switch_tolerance_reaches_every_fastest_group() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#US-1").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let tolerances = |o: &RuntimeOptions| -> Vec<u64> {
            let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), o)).unwrap();
            doc["proxy-groups"].as_array().unwrap().iter().filter(|g| g["type"] == "url-test").map(|g| g["tolerance"].as_u64().unwrap()).collect()
        };
        let mut o = opts();
        o.custom_rules = vec![Rule::new(RuleKind::DomainSuffix, "example.com", "country:US")];
        assert_eq!(tolerances(&o), [50, 50], "Auto and the US group");
        o.auto_tolerance = 200;
        assert_eq!(tolerances(&o), [200, 200]);
        o.auto_tolerance = 999_999;
        assert_eq!(tolerances(&o), [30000, 30000], "never moves to a faster server");
        let raw = "proxies:\n  - {name: US-2, type: trojan, server: a, port: 443, password: x}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [US-2]}\nrules:\n  - MATCH,Sel\n";
        o.auto_tolerance = 120;
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        let group = doc["proxy-groups"].as_array().unwrap().iter().find(|g| g["type"] == "url-test").unwrap();
        assert_eq!(group["tolerance"], 120);
    }

    #[test]
    fn the_test_address_can_be_changed() {
        let mut o = RuntimeOptions::default();
        assert_eq!(o.test_url(), TEST_URL);
        assert!(o.test_url_problem().is_none());
        o.test_url = " https://cp.cloudflare.com/generate_204 ".into();
        assert_eq!(o.test_url(), "https://cp.cloudflare.com/generate_204");
        assert!(o.test_url_problem().is_none());
        for bad in ["cp.cloudflare.com", "ftp://x", "https://", "https:///x", "https://a b"] {
            o.test_url = bad.into();
            assert!(o.test_url_problem().is_some(), "{bad}");
        }
        o.test_url = "http://example.com/204".into();
        let nodes = vec![parse_link("trojan://x@a.example:443#A").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let yaml = from_nodes(&nodes, &p, &Bridges::new(), &o);
        assert!(yaml.contains("http://example.com/204"), "{yaml}");
        assert!(!yaml.contains(TEST_URL));
    }

    use super::*;
    use crate::compat::{CorePreference, plan};
    use crate::links::parse_link;

    fn opts() -> RuntimeOptions {
        RuntimeOptions { secret: "s3cret".into(), ..Default::default() }
    }

    /// Without the routing data nothing in the config may make Mihomo load it, or Mihomo
    /// would try to download it and refuse to start where that fails.
    #[test]
    fn without_routing_data_nothing_needs_it() {
        let raw = "proxies:\n  - {name: A, type: trojan, server: a, port: 443, password: x}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [A]}\n\
sniffer:\n  skip-domain: ['geosite:cn', example.org]\nsub-rules:\n  s: ['GEOSITE,cn,DIRECT', 'MATCH,Sel']\n\
dns:\n  enable: true\n  fake-ip-filter: ['geosite:private', example.com]\n  nameserver-policy:\n    'geosite:cn': [223.5.5.5]\n    'example.com': [1.1.1.1]\n  fallback-filter: {geoip: true, geoip-code: CN}\n\
rules:\n  - GEOSITE,category-games,DIRECT\n  - AND,((GEOIP,RU),(NETWORK,UDP)),DIRECT\n  - DOMAIN,mine.example,DIRECT\n  - MATCH,Sel\n";
        let mut o = opts();
        o.presets = vec![Preset::ProxyBlockedRu, Preset::DirectRu, Preset::BlockAds];
        o.custom_rules = vec![Rule::new(RuleKind::Geosite, "steam", "DIRECT")];
        o.apply_rules_to_clash_profiles = true;
        o.without_geodata = true;
        let text = merge_clash(raw, &o).unwrap();
        let upper = text.to_ascii_uppercase();
        assert!(!upper.contains("GEOSITE,") && !upper.contains("GEOIP,"), "{text}");
        let doc: Value = serde_yaml_ng::from_str(&text).unwrap();
        let policies: Vec<&String> = doc["dns"]["nameserver-policy"].as_object().unwrap().keys().collect();
        assert_eq!(policies, ["example.com"]);
        assert_eq!(doc["dns"]["fake-ip-filter"], json!(["example.com"]));
        assert_eq!(doc["sniffer"]["skip-domain"], json!(["example.org"]));
        assert_eq!(doc["sub-rules"]["s"], json!(["MATCH,Sel"]));
        assert_eq!(doc["dns"]["fallback-filter"]["geoip"], false);
        assert_eq!(doc["geo-auto-update"], false);
        let rules: Vec<&str> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        assert!(rules.contains(&"DOMAIN,mine.example,DIRECT") && rules.contains(&"MATCH,Sel"), "{rules:?}");
        // "Only blocked sites" can't tell what is blocked without the data: everything
        // goes through the proxy meanwhile.
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &plan(&nodes, CorePreference::Auto), &Bridges::new(), &o)).unwrap();
        assert_eq!(doc["rules"].as_array().unwrap().last().unwrap(), "MATCH,Proxy");
        assert!(doc["rules"].as_array().unwrap().iter().all(|r| !r.as_str().unwrap().starts_with("GEO")), "{:?}", doc["rules"]);
        assert_eq!(doc["geo-auto-update"], false);
    }

    #[test]
    fn nodes_profile_has_groups_rules_and_bridges() {
        let nodes = vec![
            parse_link("vless://id@a.example:443?security=tls&type=xhttp&path=/x#XH").unwrap(),
            parse_link("trojan://pw@b.example:443#TR").unwrap(),
        ];
        let p = plan(&nodes, CorePreference::Auto);
        let bridges = Bridges::from([("XH".to_string(), 17001)]);
        let mut o = opts();
        o.local_password = "pw".into();
        let y = from_nodes(&nodes, &p, &bridges, &o);
        let doc: Value = serde_yaml_ng::from_str(&y).unwrap();
        assert_eq!(doc["mixed-port"], 7890);
        assert_eq!(doc["external-controller"], "127.0.0.1:9097");
        let proxies = doc["proxies"].as_array().unwrap();
        assert_eq!(proxies[0]["type"], "socks5");
        assert_eq!((proxies[0]["username"].as_str(), proxies[0]["password"].as_str()), (Some("kova"), Some("pw")), "the bridge needs Kova's login");
        assert_eq!(proxies[0]["port"], 17001);
        assert_eq!(proxies[1]["type"], "trojan");
        assert_eq!(doc["proxy-groups"][0]["proxies"][0], AUTO);
        let rules: Vec<&str> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        assert!(rules.contains(&"GEOIP,RU,DIRECT"));
        assert!(rules.contains(&"GEOSITE,category-ads-all,REJECT"));
        assert_eq!(*rules.last().unwrap(), "MATCH,Proxy");
        assert!(doc["dns"]["nameserver-policy"]["geosite:category-ru"].is_array());
    }

    #[test]
    fn bridge_traffic_bypasses_tun_and_rules() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let mut o = opts();
        o.bypass_processes = vec!["xray.exe".into()];
        o.tun_exclude = vec!["203.0.113.9/32".into()];
        let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        assert_eq!(doc["rules"][0], "PROCESS-NAME,xray.exe,DIRECT");
        assert_eq!(doc["tun"]["route-exclude-address"][0], "203.0.113.9/32");
        // Per-run values are never stored with the settings.
        let saved: RuntimeOptions = serde_json::from_str(&serde_json::to_string(&o).unwrap()).unwrap();
        assert!(saved.bypass_processes.is_empty() && saved.tun_exclude.is_empty());
    }

    #[test]
    fn blocked_only_preset_overrides_a_clash_catch_all() {
        let raw = "proxies:\n  - {name: A, type: trojan, server: a, port: 443, password: x}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [A]}\nrules:\n  - DOMAIN,x.example,Sel\n  - MATCH,Sel\n";
        let mut o = opts();
        o.presets = vec![Preset::ProxyBlockedRu];
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        let rules: Vec<&str> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        assert_eq!(rules[0], "GEOSITE,ru-blocked,Sel");
        assert_eq!(*rules.last().unwrap(), "MATCH,DIRECT");
        assert!(!rules.contains(&"MATCH,Sel"));
    }

    const OWN_RULES: &str = "proxies:\n  - {name: A, type: trojan, server: a, port: 443, password: x}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [A]}\n  - {name: Work, type: select, proxies: [DIRECT, A]}\n\
rule-providers:\n  mine: {type: http, behavior: domain, url: 'https://example.com/mine.txt', path: ./mine.yaml, interval: 3600}\n\
rules:\n  - DOMAIN-SUFFIX,corp.example,Work\n  - RULE-SET,mine,Sel\n  - GEOSITE,google,Sel\n  - MATCH,Sel\n";

    fn merged_rules(raw: &str, o: &RuntimeOptions) -> Vec<String> {
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, o).unwrap()).unwrap();
        doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_string()).collect()
    }

    #[test]
    fn mihomo_writes_idna_rules_at_their_hit_count_positions() {
        use RuleKind::*;
        let mut o = opts();
        o.apply_rules_to_clash_profiles = true;
        o.bypass_processes = vec!["xray.exe".into()];
        o.custom_rules = vec![
            Rule::new(Domain, "Пример.РФ", "REJECT"),
            Rule::new(DomainSuffix, "рф", "DIRECT"),
            Rule::new(DomainKeyword, "пример", "REJECT"),
        ];
        let raw = "proxies: []\nrules:\n  - DOMAIN-SUFFIX,рф,REJECT\n  - MATCH,DIRECT\n";
        let imported = Imported::read(raw);
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let config: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        let generated: Vec<_> = config["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_string()).collect();
        let merged = merged_rules(raw, &o);

        let expected = [
            "OR,((DOMAIN,Пример.РФ),(DOMAIN,xn--e1afmkfd.xn--p1ai)),REJECT",
            "OR,((DOMAIN-SUFFIX,рф),(DOMAIN-SUFFIX,xn--p1ai)),DIRECT",
            "DOMAIN-KEYWORD,пример,REJECT",
        ];
        for (profile, rules) in [(None, &generated), (Some(&imported), &merged)] {
            let places = custom_rule_places(&o, profile);
            assert_eq!(places, [Some(1), Some(2), Some(3)]);
            for (at, expected) in places.into_iter().zip(expected) {
                assert_eq!(rules[at.unwrap()], expected);
            }
        }
        assert!(merged.iter().any(|r| r == "DOMAIN-SUFFIX,рф,REJECT"));
        let scope = smart_scope(&o, false);
        assert!(scope.user_rules.contains("OR(((Domain,пример.рф) || (Domain,xn--e1afmkfd.xn--p1ai)))"));
        assert!(scope.user_rules.contains("OR(((DomainSuffix,рф) || (DomainSuffix,xn--p1ai)))"));
        assert!(scope.user_rules.contains("DomainKeyword(пример)"));
    }

    /// The profile's own rules keep deciding what they match; the preset only turns the
    /// profile's final catch-all into DIRECT.
    #[test]
    fn blocked_only_preset_keeps_the_profiles_own_rules() {
        let mut o = opts();
        o.apply_rules_to_clash_profiles = true;
        let off = merged_rules(OWN_RULES, &o);
        o.presets = vec![Preset::ProxyBlockedRu];
        let on = merged_rules(OWN_RULES, &o);
        let own = ["DOMAIN-SUFFIX,corp.example,Work", "RULE-SET,mine,Sel", "GEOSITE,google,Sel"];
        let at = |rules: &[String], r: &str| rules.iter().position(|x| x == r).unwrap_or_else(|| panic!("{r} is gone: {rules:?}"));
        for r in own {
            assert!(at(&on, r) > at(&on, "GEOSITE,ru-blocked,Sel"), "the preset's rules come first: {on:?}");
        }
        assert!(at(&on, own[0]) < at(&on, own[1]) && at(&on, own[1]) < at(&on, own[2]), "{on:?}");
        assert_eq!(on.last().unwrap(), "MATCH,DIRECT");
        assert_eq!(on.iter().filter(|r| r.starts_with("MATCH,")).count(), 1, "{on:?}");
        // The same rules without the preset, and its catch-all untouched.
        assert_eq!(off.last().unwrap(), "MATCH,Sel");
        for r in own {
            assert!(off.iter().any(|x| x == r));
        }
    }

    /// A catch-all that ends the traffic itself (DIRECT, a reject) stays; any group target,
    /// the main group or another select, becomes DIRECT; a profile with none gets one.
    #[test]
    fn blocked_only_preset_changes_only_a_proxied_catch_all() {
        let mut o = opts();
        o.apply_rules_to_clash_profiles = true;
        o.presets = vec![Preset::ProxyBlockedRu];
        let work = OWN_RULES.replace("MATCH,Sel", "MATCH,Work");
        assert_eq!(merged_rules(&work, &o).last().unwrap(), "MATCH,DIRECT", "a separate group stays proxied otherwise");
        for kept in ["MATCH,DIRECT", "MATCH,REJECT", "MATCH,REJECT-DROP"] {
            let raw = OWN_RULES.replace("MATCH,Sel", kept);
            assert_eq!(merged_rules(&raw, &o).last().unwrap(), kept);
        }
        // Only the upper-case built-ins end the traffic; a group that happens to be called
        // "direct" or "Reject" is still a proxied group.
        for group in ["MATCH,direct", "MATCH,Direct", "MATCH,reject", "MATCH,Reject-Drop"] {
            let raw = OWN_RULES.replace("MATCH,Sel", group);
            assert_eq!(merged_rules(&raw, &o).last().unwrap(), "MATCH,DIRECT", "{group}");
        }
        let none = OWN_RULES.replace("  - MATCH,Sel\n", "");
        let rules = merged_rules(&none, &o);
        assert_eq!(rules.last().unwrap(), "MATCH,DIRECT");
        assert!(rules.iter().any(|r| r == "GEOSITE,google,Sel"), "{rules:?}");
    }

    /// A lowercase rule type is still the catch-all: no second one is added.
    #[test]
    fn blocked_only_preset_reads_a_lowercase_catch_all() {
        let mut o = opts();
        o.apply_rules_to_clash_profiles = true;
        o.presets = vec![Preset::ProxyBlockedRu];
        let raw = OWN_RULES.replace("MATCH,Sel", "match,Sel");
        let rules = merged_rules(&raw, &o);
        assert_eq!(rules.last().unwrap(), "MATCH,DIRECT");
        assert_eq!(rules.iter().filter(|r| r.to_ascii_lowercase().starts_with("match,")).count(), 1, "{rules:?}");
        // Without the preset, with smart routing on, the learned rules go right before the
        // lowercase catch-all.
        o.presets = vec![Preset::DirectRu];
        o.smart = Some(SmartRuntime { lists_url: "http://127.0.0.1:5000/t/".into(), direct_port: 5001, proxy_port: 5002, password: "pw".into(), scope: Default::default() });
        let rules = merged_rules(&raw, &o);
        assert_eq!(rules.iter().filter(|r| r.to_ascii_lowercase().starts_with("match,")).count(), 1, "{rules:?}");
        assert_eq!(rules.last().unwrap(), "match,Sel");
        let learned = rules.iter().rposition(|r| r.contains("kova-learned-")).expect("learned rules are present");
        assert_eq!(learned + 2, rules.len(), "the learned rules end right before the catch-all: {rules:?}");
    }

    /// A catch-all that named a server the user hid moves to the main group first, so it
    /// is a proxied catch-all like any other and ends as DIRECT.
    #[test]
    fn blocked_only_preset_turns_a_hidden_servers_catch_all_direct() {
        let mut o = opts();
        o.apply_rules_to_clash_profiles = true;
        o.presets = vec![Preset::ProxyBlockedRu];
        o.hidden_countries = vec!["RU".into()];
        let raw = "proxies:\n  - {name: RU-1, type: trojan, server: a, port: 443, password: x}\n  - {name: DE-1, type: trojan, server: b, port: 443, password: x}\nproxy-groups:\n  - {name: Sel, type: select, proxies: [RU-1, DE-1]}\nrules:\n  - DOMAIN-SUFFIX,corp.example,DE-1\n  - MATCH,RU-1\n";
        let rules = merged_rules(raw, &o);
        assert_eq!(rules.last().unwrap(), "MATCH,DIRECT", "{rules:?}");
        assert_eq!(rules.iter().filter(|r| r.starts_with("MATCH,")).count(), 1, "{rules:?}");
        assert!(rules.iter().any(|r| r == "DOMAIN-SUFFIX,corp.example,DE-1"), "{rules:?}");
    }

    /// Smart routing's learned lists go in front of the profile's catch-all, which is the
    /// single final rule, now DIRECT.
    #[test]
    fn blocked_only_preset_with_smart_routing_keeps_one_final_catch_all() {
        let mut o = opts();
        o.apply_rules_to_clash_profiles = true;
        o.presets = vec![Preset::ProxyBlockedRu];
        o.smart = Some(SmartRuntime { lists_url: "http://127.0.0.1:5000/t/".into(), direct_port: 5001, proxy_port: 5002, password: "pw".into(), scope: Default::default() });
        let rules = merged_rules(OWN_RULES, &o);
        let at = |r: &str| rules.iter().position(|x| x == r).unwrap_or_else(|| panic!("{r} is missing: {rules:?}"));
        assert!(at("GEOSITE,ru-blocked,Sel") < at("DOMAIN-SUFFIX,corp.example,Work"), "{rules:?}");
        assert!(at("GEOSITE,google,Sel") < at("RULE-SET,kova-learned-direct,DIRECT"), "{rules:?}");
        assert!(at("RULE-SET,kova-learned-direct,DIRECT") < at("RULE-SET,kova-learned-proxy,Sel"), "{rules:?}");
        assert_eq!(rules.last().unwrap(), "MATCH,DIRECT");
        assert_eq!(rules.iter().filter(|r| r.starts_with("MATCH,")).count(), 1, "{rules:?}");
        assert_eq!(at("RULE-SET,kova-learned-proxy-ip,Sel,no-resolve") + 1, rules.len() - 1, "the learned lists end right before the catch-all: {rules:?}");
    }

    /// Rules the user's own list and the other presets add stay in a links profile too.
    #[test]
    fn blocked_only_preset_changes_only_the_catch_all_of_a_links_profile() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let mut o = opts();
        o.custom_rules = vec![Rule::new(RuleKind::DomainSuffix, "corp.example", "DIRECT")];
        o.presets = vec![Preset::DirectRu];
        let text = |o: &RuntimeOptions| -> Vec<String> {
            let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), o)).unwrap();
            doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_string()).collect()
        };
        let off = text(&o);
        o.presets = vec![Preset::ProxyBlockedRu, Preset::DirectRu];
        let on = text(&o);
        assert_eq!(off.last().unwrap(), "MATCH,Proxy");
        assert_eq!(on.last().unwrap(), "MATCH,DIRECT");
        for r in &off[..off.len() - 1] {
            assert!(on.contains(r), "{r} is gone: {on:?}");
        }
        assert_eq!(on.len(), off.len() + 2, "only the preset's own two rules are added: {on:?}");
    }

    /// Whose each rule of `config` is, in order, as the look-up of a route tells it.
    fn owned(config: &str, o: &RuntimeOptions, clash: Option<&str>) -> Vec<(String, Owner)> {
        let doc: Value = serde_yaml_ng::from_str(config).unwrap();
        let rules: Vec<String> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_string()).collect();
        let owners = rule_owners(o, clash.map(Imported::read).as_ref());
        rules
            .iter()
            .enumerate()
            .map(|(i, line)| {
                let parts: Vec<&str> = line.split(',').collect();
                let (kind, payload, target) = match parts[0] {
                    "MATCH" => ("Match", "", parts[1]),
                    "RULE-SET" => ("RuleSet", parts[1], parts[2]),
                    kind => (kind, parts[1], parts[2]),
                };
                (line.clone(), owners.of(i, rules.len(), kind, payload, target))
            })
            .collect()
    }

    /// The owners as runs: how many rules in a row have each.
    fn runs(owned: &[(String, Owner)]) -> Vec<(Owner, usize)> {
        let mut out: Vec<(Owner, usize)> = Vec::new();
        for (_, owner) in owned {
            match out.last_mut() {
                Some((o, n)) if o == owner => *n += 1,
                _ => out.push((*owner, 1)),
            }
        }
        out
    }

    #[test]
    fn every_rule_of_a_config_is_told_whose_it_is() {
        use Owner::{Builtin, Learned, Profile, Torrent, User};
        let blocked = Owner::Preset { preset: Preset::ProxyBlockedRu };
        let ads = Owner::Preset { preset: Preset::BlockAds };
        let torrents = TORRENT_CLIENTS.len();
        let mut o = opts();
        o.bypass_processes = vec!["xray.exe".into()];
        // The same rule as the profile below has, and one too broken to be used.
        o.custom_rules = vec![Rule::new(RuleKind::DomainSuffix, "corp.example", "DIRECT"), Rule::new(RuleKind::IpCidr, "broken", "DIRECT")];
        o.torrent = Some(TorrentRoute::Block);
        o.presets = vec![Preset::BlockAds, Preset::ProxyBlockedRu];
        o.smart = Some(SmartRuntime { lists_url: "http://127.0.0.1:5000/t/".into(), direct_port: 5001, proxy_port: 5002, password: "pw".into(), scope: Default::default() });

        // A profile of servers: every rule is Kova's.
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let list = |o: &RuntimeOptions| owned(&from_nodes(&nodes, &p, &Bridges::new(), o), o, None);
        assert_eq!(runs(&list(&o)), [(Builtin, 1), (User, 1), (Torrent, torrents), (blocked, 2), (ads, 1), (Learned, 4), (Builtin, 5), (blocked, 1)]);
        // Whether or not the rules are applied to Clash profiles.
        o.apply_rules_to_clash_profiles = false;
        assert_eq!(runs(&list(&o)), [(Builtin, 1), (User, 1), (Torrent, torrents), (blocked, 2), (ads, 1), (Learned, 4), (Builtin, 5), (blocked, 1)]);
        o.apply_rules_to_clash_profiles = true;
        // Without the routing data the rules that need it are gone, and so is the preset's
        // catch-all.
        let without = RuntimeOptions { without_geodata: true, ..o.clone() };
        assert_eq!(runs(&list(&without)), [(Builtin, 1), (User, 1), (Torrent, torrents), (Learned, 4), (Builtin, 5)]);

        // A Clash profile with rules, "only blocked sites": its catch-all is the preset's.
        let merged = |o: &RuntimeOptions, raw: &str| owned(&merge_clash(raw, o).unwrap(), o, Some(raw));
        let list = merged(&o, OWN_RULES);
        assert_eq!(runs(&list), [(Builtin, 1), (User, 1), (Torrent, torrents), (blocked, 2), (ads, 1), (Builtin, 5), (Profile, 3), (Learned, 4), (blocked, 1)], "{list:?}");
        // One that ends direct by itself keeps its catch-all.
        let ends_direct = OWN_RULES.replace("MATCH,Sel", "MATCH,DIRECT");
        assert_eq!(runs(&merged(&o, &ends_direct)).last(), Some(&(Profile, 1)));

        // Without that preset, corrections of the profile's rules go first among them.
        o.presets = vec![Preset::BlockAds];
        o.smart_profile_rules = true;
        let list = merged(&o, OWN_RULES);
        assert_eq!(runs(&list), [(Builtin, 1), (User, 1), (Torrent, torrents), (ads, 1), (Learned, 4), (Profile, 4)], "{list:?}");

        // Not applied: all the profile's, also what reads like Kova's or the user's.
        o.apply_rules_to_clash_profiles = false;
        o.presets = vec![Preset::ProxyBlockedRu];
        let raw = OWN_RULES.replace("  - MATCH,Sel", "  - GEOSITE,private,DIRECT\n  - MATCH,DIRECT");
        let list = merged(&o, &raw);
        assert_eq!(runs(&list), [(Builtin, 1), (Profile, 5)], "{list:?}");
    }

    /// A rule switched off is in no config, nothing is made for it, and the others are
    /// found in the config where `custom_rule_places` says (what the hit counts rely on).
    #[test]
    fn a_rule_switched_off_is_left_out_and_the_places_of_the_others_hold() {
        let rule = |kind, value: &str, target: &str, disabled| Rule { kind, value: value.into(), target: target.into(), disabled, server: None, note: None, group: None };
        let mut o = opts();
        o.bypass_processes = vec!["xray.exe".into(), "kova.exe".into()];
        o.presets = vec![Preset::BlockAds];
        o.torrent = Some(TorrentRoute::Block);
        o.smart_routing = true;
        o.custom_rules = vec![
            rule(RuleKind::DomainSuffix, "a.example", "DIRECT", false),
            rule(RuleKind::DomainSuffix, "off.example", "country:US", true),
            rule(RuleKind::IpCidr, "broken", "DIRECT", false),
            rule(RuleKind::Geosite, "off-list", "REJECT", true),
            rule(RuleKind::Domain, "b.example", "REJECT", false),
        ];
        let lines = |text: &str| -> Vec<String> {
            let doc: Value = serde_yaml_ng::from_str(text).unwrap();
            doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap().to_string()).collect()
        };
        let nodes = vec![parse_link("trojan://pw@b.example:443#US%201").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let from_servers = |o: &RuntimeOptions| from_nodes(&nodes, &p, &Bridges::new(), o);
        let text = from_servers(&o);
        let rules = lines(&text);
        // After the two programs kept direct, and the unreadable rule takes no place.
        assert_eq!(custom_rule_places(&o, None), [Some(2), None, None, None, Some(3)]);
        assert_eq!(rules[2], "DOMAIN-SUFFIX,a.example,DIRECT");
        assert_eq!(rules[3], "DOMAIN,b.example,REJECT");
        assert_eq!(rule_owners(&o, None).head[2..4], [Owner::User; 2]);
        assert!(!text.contains("off.example") && !text.contains("off-list") && !text.contains("US · fastest"), "{text}");
        let scope = smart_scope(&o, false);
        assert!(scope.user_rules.contains("DomainSuffix(a.example)") && !scope.user_rules.contains("DomainSuffix(off.example)"));

        // Switched on, the same rule takes its place, and the country its group.
        o.custom_rules[1].disabled = false;
        let text = from_servers(&o);
        assert_eq!(custom_rule_places(&o, None), [Some(2), Some(3), None, None, Some(4)]);
        assert_eq!(lines(&text)[3], "DOMAIN-SUFFIX,off.example,US · fastest");
        assert!(text.contains("US · fastest") && smart_scope(&o, false).user_rules.contains("DomainSuffix(off.example)"));

        // In a Clash profile: where the user's rules apply, and not where they don't.
        o.custom_rules[1].disabled = true;
        let imported = Imported::read(OWN_RULES);
        let rules = merged_rules(OWN_RULES, &o);
        let places = custom_rule_places(&o, Some(&imported));
        assert_eq!(places, [Some(2), None, None, None, Some(3)]);
        assert_eq!((rules[2].as_str(), rules[3].as_str()), ("DOMAIN-SUFFIX,a.example,DIRECT", "DOMAIN,b.example,REJECT"));
        assert!(!rules.iter().any(|r| r.contains("off.example") || r.contains("off-list")), "{rules:?}");
        o.apply_rules_to_clash_profiles = false;
        assert_eq!(custom_rule_places(&o, Some(&imported)), [None; 5]);
        assert_eq!(custom_rule_places(&o, None), [Some(2), None, None, None, Some(3)], "a profile of servers always has them");

        // Without the routing data a rule on a list has no place either.
        o.custom_rules[3].disabled = false;
        assert_eq!(custom_rule_places(&o, None)[3], Some(3));
        o.without_geodata = true;
        assert_eq!(custom_rule_places(&o, None), [Some(2), None, None, None, Some(3)]);
    }

    #[test]
    fn what_mihomo_sniffs_and_renames_is_read_from_the_settings() {
        let listed = sniffer();
        for protocol in ["HTTP", "TLS"] {
            for ports in listed["sniff"][protocol]["ports"].as_array().unwrap() {
                let text = ports.as_str().map_or_else(|| ports.to_string(), String::from);
                let (from, to) = text.split_once('-').unwrap_or((&text, &text));
                for port in [from, to] {
                    assert!(sniffs_port(port.parse().unwrap()), "{port}");
                }
            }
        }
        assert!([80, 443, 8080, 8443, 8880].into_iter().all(sniffs_port));
        assert!(![53, 79, 81, 8079, 8881, 50000].into_iter().any(sniffs_port));

        let raw = "hosts:\n  a.example: real.example\n  b.example: 203.0.113.7\n  c.example: [203.0.113.8, '2001:db8::1']\n  d.example: 'x:443 --> y'\n  e.example: 'two words'\nsniffer: {enable: true}\n";
        let (own, plain) = (Imported::read(raw), Imported::read(OWN_RULES));
        assert_eq!(own.host_aliases(), ["real.example"]);
        assert!(own.has_own_sniffer() && !plain.has_own_sniffer() && plain.host_aliases().is_empty());
    }

    #[test]
    fn smart_routing_lists_come_before_the_catch_all() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let mut o = opts();
        o.presets = vec![Preset::ProxyBlockedRu];
        o.smart = Some(SmartRuntime { lists_url: "http://127.0.0.1:5000/t/".into(), direct_port: 5001, proxy_port: 5002, password: "pw".into(), scope: Default::default() });
        let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        let rules: Vec<&str> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        let at = |r: &str| rules.iter().position(|x| x.starts_with(r)).unwrap();
        assert!(at("GEOSITE,ru-blocked") < at("RULE-SET,kova-learned-direct,DIRECT"));
        assert!(at("RULE-SET,kova-learned-proxy,Proxy") < at("GEOSITE,private"));
        assert!(at("RULE-SET,kova-learned-proxy-ip,Proxy,no-resolve") < at("GEOSITE,private"));
        assert_eq!(doc["rule-providers"]["kova-learned-proxy-ip"]["behavior"], "ipcidr");
        assert_eq!(doc["rule-providers"]["kova-learned-proxy"]["behavior"], "domain");
        assert_eq!(*rules.last().unwrap(), "MATCH,DIRECT");
        assert_eq!(doc["rule-providers"]["kova-learned-proxy"]["url"], "http://127.0.0.1:5000/t/kova-learned-proxy.txt");
        assert_eq!(doc["listeners"][0]["proxy"], "DIRECT");
        assert_eq!(doc["listeners"][1]["proxy"], "Proxy");
        assert_eq!(doc["listeners"][1]["listen"], "127.0.0.1");

        o.smart = None;
        let plain: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        assert!(plain["rule-providers"].is_null() && plain["listeners"].is_null());
    }

    #[test]
    fn stall_checks_need_a_private_login_and_a_restart() {
        let nodes = [parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let links = |o: &RuntimeOptions| from_nodes(&nodes, &p, &Bridges::new(), o);
        let mut o = opts();
        o.local_password = "shared".into();
        o.secret = "0123456789abcdef0123".into();
        let off = links(&o);
        o.stall_port = Some(5005);
        o.stall_password = "0123456789abcdef0123456789abcdef".into();
        assert_eq!(links(&o), off);

        o.switch_on_stall = true;
        let on = links(&o);
        assert!(!only_routing_differs(&off, &on, false));
        let doc: Value = serde_yaml_ng::from_str(&on).unwrap();
        assert_eq!(doc["listeners"], json!([{
            "name": "kova-stall", "type": "mixed", "listen": "127.0.0.1", "port": 5005, "udp": false,
            "proxy": PROXY, "users": [{ "username": LOCAL_USER, "password": o.stall_password }],
        }]));
        for port in [Some(0), o.stall_port] {
            assert_eq!(links(&RuntimeOptions { stall_global_port: port, ..o.clone() }), on);
        }

        o.stall_global_port = Some(5006);
        assert_eq!(links(&RuntimeOptions { switch_on_stall: false, ..o.clone() }), off);
        let both = links(&o);
        let service = sanitize_for_service(&both).unwrap();
        for text in [&both, &service] {
            let config: Value = serde_yaml_ng::from_str(text).unwrap();
            assert_eq!(config["listeners"], json!([doc["listeners"][0], {
                "name": "kova-stall-global", "type": "mixed", "listen": "127.0.0.1", "port": 5006, "udp": false,
                "proxy": "GLOBAL", "users": [{ "username": LOCAL_USER, "password": o.stall_password }],
            }]));
        }
        for port in [None, Some(0)] {
            assert_eq!(links(&RuntimeOptions { stall_port: port, ..o.clone() }), off);
        }
        for password in ["", "  ", o.local_password.as_str(), o.secret.as_str()] {
            assert_eq!(links(&RuntimeOptions { stall_password: password.into(), ..o.clone() }), off);
        }
    }

    #[test]
    fn stall_checks_use_the_clash_selector_even_without_kova_rules() {
        let raw = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
listeners:
  - {name: kova-stall, type: socks, port: 7000}
  - {Name: kova-stall-2, type: socks, port: 7001}
  - {Name: kova-stall-global, type: socks, port: 7002}
rules:
  - MATCH,DIRECT
";
        let mut o = opts();
        o.secret = "0123456789abcdef0123".into();
        o.allow_lan = true;
        o.tun.enabled = true;
        o.switch_on_stall = true;
        o.stall_port = Some(5005);
        o.stall_global_port = Some(5006);
        o.stall_password = "0123456789abcdef0123456789abcdef".into();
        o.smart = Some(SmartRuntime { lists_url: "http://127.0.0.1:5000/t/".into(), direct_port: 5001, proxy_port: 5002, password: "pw".into(), scope: Default::default() });
        for apply in [false, true] {
            o.apply_rules_to_clash_profiles = apply;
            let merged = merge_clash(raw, &o).unwrap();
            let service = sanitize_for_service(&merged).unwrap();
            for text in [&merged, &service] {
                let doc: Value = serde_yaml_ng::from_str(text).unwrap();
                let listeners = doc["listeners"].as_array().unwrap();
                assert_eq!(listeners.len(), if apply { 7 } else { 5 });
                assert_eq!(listeners[0]["name"], "kova-stall");
                assert_eq!(listeners[1]["name"], "kova-stall-2");
                assert_eq!(listeners[2]["name"], "kova-stall-global");
                assert_eq!(listeners[listeners.len() - 2], json!({
                    "name": "kova-stall-3", "type": "mixed", "listen": "127.0.0.1", "port": 5005, "udp": false,
                    "proxy": "Sel", "users": [{ "username": LOCAL_USER, "password": o.stall_password }],
                }));
                assert_eq!(listeners.last().unwrap(), &json!({
                    "name": "kova-stall-global-2", "type": "mixed", "listen": "127.0.0.1", "port": 5006, "udp": false,
                    "proxy": "GLOBAL", "users": [{ "username": LOCAL_USER, "password": o.stall_password }],
                }));
                assert_eq!(doc["rules"].as_array().unwrap().last().unwrap(), "MATCH,DIRECT");
            }
        }
        o.smart = None;
        for target in ["''", "'  '", "DIRECT"] {
            let merged = merge_clash(&raw.replace("Sel", target), &o).unwrap();
            let doc: Value = serde_yaml_ng::from_str(&merged).unwrap();
            assert_eq!(doc["listeners"].as_array().unwrap().len(), 3);
        }

        // Without a selector the main listener already targets GLOBAL.
        let merged = merge_clash("proxies: []\n", &o).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&merged).unwrap();
        assert_eq!(doc["listeners"].as_array().unwrap().len(), 1);
        assert_eq!(doc["listeners"][0]["name"], "kova-stall");
        assert_eq!(doc["listeners"][0]["port"], 5005);
        assert_eq!(doc["listeners"][0]["proxy"], "GLOBAL");
    }

    /// The tunnel Kova looks through goes into every run's config, next to whatever the
    /// profile listens on itself, and stays what it is through a reload, a start in the
    /// service and the core left after a disconnect.
    #[test]
    fn the_ready_tunnel_is_a_listener_of_this_computer_that_goes_direct() {
        let ready = json!({ "name": "kova-ready", "type": "tunnel", "listen": "127.0.0.1", "port": 5003, "network": ["tcp"], "target": "127.0.0.1:5004", "proxy": "DIRECT" });
        let mut o = opts();
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let links = |o: &RuntimeOptions| -> Value { serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), o)).unwrap() };
        assert!(links(&o)["listeners"].is_null());
        o.ready_tunnel = Some(ReadyTunnel { port: 5003, target: 5004 });
        assert_eq!(links(&o)["listeners"], json!([ready]));

        // An imported profile keeps its own listeners and tunnels, also one of that name.
        // LAN sharing opens its listeners to the network, never this one.
        let raw = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
listeners:
  - {name: kova-ready, type: socks, port: 7000}
  - {Name: kova-ready-2, type: socks, port: 7001}
tunnels:
  - tcp,127.0.0.1:6553,1.1.1.1:53,A
rules:
  - MATCH,Sel
";
        o.allow_lan = true;
        o.secret = "0123456789abcdef0123".into();
        o.smart = Some(SmartRuntime { lists_url: "http://127.0.0.1:5000/t/".into(), direct_port: 5001, proxy_port: 5002, password: "pw".into(), scope: Default::default() });
        for (apply_rules, without_geodata) in [(false, false), (true, false), (true, true)] {
            o.apply_rules_to_clash_profiles = apply_rules;
            o.without_geodata = without_geodata;
            let merged = merge_clash(raw, &o).unwrap();
            let service = sanitize_for_service(&merged).unwrap();
            for text in [&merged, &service] {
                let doc: Value = serde_yaml_ng::from_str(text).unwrap();
                let listeners = doc["listeners"].as_array().unwrap();
                let mut ours = ready.clone();
                ours["name"] = json!("kova-ready-3");
                assert_eq!(listeners.last().unwrap(), &ours, "{text}");
                assert_eq!(listeners.len(), if apply_rules { 5 } else { 3 }, "{text}");
                assert_eq!(doc["tunnels"], json!(["tcp,127.0.0.1:6553,1.1.1.1:53,A"]));
            }
            // A reload keeps it: the settings it works with still have it, and with other
            // rules the config differs in routing alone, which with another tunnel it
            // would not.
            let next = o.with_routing_of(&RuntimeOptions::default());
            assert_eq!(next.ready_tunnel, o.ready_tunnel);
            let rerouted = merge_clash(&raw.replace("MATCH,Sel", "MATCH,DIRECT"), &o).unwrap();
            assert!(rerouted != merged && only_routing_differs(&merged, &rerouted, false));
            let moved = RuntimeOptions { ready_tunnel: Some(ReadyTunnel { port: 6003, target: 6004 }), ..o.clone() };
            assert!(!only_routing_differs(&merged, &merge_clash(raw, &moved).unwrap(), false));
            // Left for the direct connections, it names no proxy and goes by the one rule.
            let direct: Value = serde_yaml_ng::from_str(&direct_only(&merged).unwrap()).unwrap();
            assert!(direct["listeners"].as_array().unwrap().iter().all(|l| l.get("proxy").is_none()));
        }

        // What isn't a list stays as it is, for Mihomo to refuse as before.
        o.smart = None;
        let doc: Value = serde_yaml_ng::from_str(&merge_clash("listeners: {name: a}
", &o).unwrap()).unwrap();
        assert_eq!(doc["listeners"], json!({ "name": "a" }));
        let doc: Value = serde_yaml_ng::from_str(&merge_clash("listeners:
", &o).unwrap()).unwrap();
        assert_eq!(doc["listeners"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn smart_routing_keeps_a_clash_profiles_own_listeners() {
        let raw = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
listeners:
  - {name: mine, type: socks, port: 7000}
rules:
  - DOMAIN,mine.example,DIRECT
  - MATCH,Sel
";
        let mut o = opts();
        o.smart = Some(SmartRuntime { lists_url: "http://127.0.0.1:5000/t/".into(), direct_port: 5001, proxy_port: 5002, password: "pw".into(), scope: Default::default() });
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        let names: Vec<&str> = doc["listeners"].as_array().unwrap().iter().map(|l| l["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["mine", "kova-probe-direct", "kova-probe-proxy"]);
        assert_eq!(doc["listeners"][2]["proxy"], "Sel");
        assert_eq!(doc["listeners"][1]["users"], json!([{ "username": "kova", "password": "pw" }]), "probe ports need Kova's login");
        let rules: Vec<&str> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        // The profile's own rules still come first; learned sites only precede its catch-all.
        let at = |r: &str| rules.iter().position(|x| *x == r).unwrap();
        assert!(at("RULE-SET,kova-learned-proxy,Sel") < at("MATCH,Sel"));
        assert!(at("DOMAIN,mine.example,DIRECT") < at("RULE-SET,kova-learned-direct,DIRECT"));
        assert_eq!(*rules.last().unwrap(), "MATCH,Sel");

        // Allowed to correct the profile's rules: learned sites come before them.
        o.smart_profile_rules = true;
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        let rules: Vec<&str> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        let at = |r: &str| rules.iter().position(|x| *x == r).unwrap();
        assert!(at("RULE-SET,kova-learned-proxy,Sel") < at("DOMAIN,mine.example,DIRECT"));
    }

    #[test]
    fn own_rules_are_named_as_mihomo_logs_them() {
        let mut o = opts();
        o.presets = vec![Preset::DirectRu];
        o.custom_rules = vec![Rule::new(RuleKind::DomainSuffix, "example.org", PROXY)];
        o.bypass_processes = vec!["xray.exe".into()];
        let s = smart_scope(&o, false);
        for k in ["GeoSite(category-ru)", "GeoIP(ru)"] {
            assert!(s.preset_rules.contains(k), "{k} missing from {:?}", s.preset_rules);
        }
        assert!(s.user_rules.contains("DomainSuffix(example.org)"));
        for k in ["IPCIDR(10.0.0.0/8)", "ProcessName(xray.exe)", "RuleSet(kova-learned-proxy)"] {
            assert!(s.internal_rules.contains(k), "{k} missing from {:?}", s.internal_rules);
        }
        assert!(!s.user_rules.contains("GeoSite(category-games)"));

        // The payload Mihomo logs for each rule Kova writes.
        use RuleKind::*;
        let written = [
            (Domain, "Upper.Example.ORG", "Domain(upper.example.org)"),
            (Domain, "\u{130}stanbul.example", "OR(((Domain,istanbul.example) || (Domain,xn--istanbul-o0e.example)))"),
            (Domain, "XN--E1AYBC.XN--P1AI", "Domain(xn--e1aybc.xn--p1ai)"),
            (DomainSuffix, " РФ ", "OR(((DomainSuffix,рф) || (DomainSuffix,xn--p1ai)))"),
            (DomainKeyword, "ΟΔΟΣ", "DomainKeyword(οδοσ)"),
            (Geosite, " Category-RU@ads ", "GeoSite(Category-RU@ads)"),
            (Geoip, "PRIVATE", "GeoIP(private)"),
            (Geoip, "!CN", "GeoIP(!cn)"),
            (IpCidr, "10.1.2.3/8", "IPCIDR(10.1.2.3/8)"),
            (IpCidr, "2001:0DB8:0:0::1/32", "IPCIDR(2001:db8::1/32)"),
            (IpCidr, "::FFFF:102:304/120", "IPCIDR(1.2.3.4/24)"),
            (IpCidr, "::1.2.3.4/128", "IPCIDR(::102:304/128)"),
            (IpCidr, "2001:db8:0:0:1:0:0:1/64", "IPCIDR(2001:db8::1:0:0:1/64)"),
            (ProcessName, " My App.EXE ", "ProcessName(My App.EXE)"),
            (Match, "ignored", "Match"),
        ];
        o.custom_rules = written.iter().map(|(kind, value, _)| Rule::new(*kind, *value, PROXY)).collect();
        o.torrent = Some(TorrentRoute::Direct);
        let s = smart_scope(&o, false);
        for (_, value, k) in written {
            assert!(s.user_rules.contains(k), "{value:?}: {k} missing from {:?}", s.user_rules);
        }
        assert_eq!(s.user_rules.len(), written.len());
        // Program names keep their case: both spellings of a torrent client are rules.
        for k in ["ProcessName(deluge)", "ProcessName(Deluge)"] {
            assert!(s.internal_rules.contains(k), "{k} missing from {:?}", s.internal_rules);
        }
    }

    #[test]
    fn android_uses_the_interface_it_is_given() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let mut o = opts();
        o.tun.enabled = true;
        o.tun_fd = Some(42);
        let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        assert_eq!(doc["tun"]["file-descriptor"], 42);
        assert_eq!(doc["tun"]["auto-route"], false);
        assert_eq!(doc["find-process-mode"], "off");
        assert!(doc.get("authentication").is_none(), "no password, no login");

        // Every app on the phone can reach the proxy port: it asks for Kova's login.
        o.local_password = "pw".into();
        let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        assert_eq!(doc["authentication"], json!(["kova:pw"]));
        assert_eq!(doc["skip-auth-prefixes"], json!([]));
        o.tun_fd = None;
        let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        assert!(doc.get("authentication").is_none(), "the desktop system proxy can't send a login");
        // Shared with the network: other devices need the login, this computer doesn't.
        o.allow_lan = true;
        let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        assert_eq!(doc["authentication"], json!(["kova:pw"]));
        assert_eq!(doc["skip-auth-prefixes"], json!(["127.0.0.0/8", "::1/128"]));
        let saved: RuntimeOptions = serde_json::from_str(&serde_json::to_string(&o).unwrap()).unwrap();
        assert_eq!(saved.tun_fd, None, "a descriptor is never stored");
    }

    #[test]
    fn a_profiles_own_ports_stay_on_this_computer() {
        let raw = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
listeners:
  - {name: open, type: mixed, port: 7000}
  - {name: wide, type: socks, port: 7001, listen: 0.0.0.0, users: []}
tunnels:
  - tcp/udp,0.0.0.0:6553,1.1.1.1:53,A
  - {network: [tcp], address: '[::]:6554', target: example.com:80, proxy: A}
dns:
  enable: true
  listen: 0.0.0.0:1053
rules:
  - MATCH,A
";
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &opts()).unwrap()).unwrap();
        assert_eq!(doc["listeners"][0]["listen"], "127.0.0.1", "no address means every address");
        assert_eq!(doc["listeners"][1]["listen"], "127.0.0.1");
        assert!(doc["listeners"][1].get("users").is_none(), "on a phone every app reaches this port: Kova's login, not none");
        assert_eq!(doc["tunnels"][0], "tcp/udp,127.0.0.1:6553,1.1.1.1:53,A");
        assert_eq!(doc["tunnels"][1]["address"], "127.0.0.1:6554");
        assert_eq!(doc["dns"]["listen"], "127.0.0.1:1053", "the profile's DNS server too");

        let mut o = opts();
        o.allow_lan = true;
        o.local_password = "pw".into();
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        assert_eq!(doc["listeners"][1]["listen"], "0.0.0.0", "shared on purpose");
        assert!(doc["listeners"][1].get("users").is_none(), "an empty list would skip Kova's login");
        assert_eq!(doc["authentication"], json!(["kova:pw"]));
        assert_eq!(doc["tunnels"][0], "tcp/udp,127.0.0.1:6553,1.1.1.1:53,A", "tunnels take no login");
        assert_eq!(doc["dns"]["listen"], "0.0.0.0:1053", "shared on purpose");
    }

    #[test]
    fn tunnel_settings_keep_explicit_loopbacks_through_import_and_service() {
        let raw = "secret: 0123456789abcdef0123
external-controller: 127.0.0.1:61000
allow-lan: true
listeners:
  - {name: dns-forward, type: tunnel, listen: '::1', port: 5353, network: [udp], target: '127.0.0.1:53'}
  - {name: local-forward, type: tunnel, port: 8081, network: [tcp], target: '127.0.0.1:8080'}
tunnels:
  - 'tcp,[::1]:9000,127.0.0.1:8080'
  - {network: [tcp], address: '127.0.0.2:9001', target: '127.0.0.1:8080'}
";
        let o = RuntimeOptions { allow_lan: true, secret: "0123456789abcdef0123".into(), ..opts() };
        let configs = [sanitize_for_service(raw).unwrap(), merge_clash(raw, &o).unwrap()];
        for config in configs {
            let doc: Value = serde_yaml_ng::from_str(&config).unwrap();
            assert_eq!(doc["listeners"][0]["listen"], "::1");
            assert_eq!(doc["listeners"][1]["listen"], "127.0.0.1");
            assert_eq!(doc["tunnels"][0], "tcp,[::1]:9000,127.0.0.1:8080");
            assert_eq!(doc["tunnels"][1]["address"], "127.0.0.2:9001");
        }
    }

    #[test]
    fn mihomo_never_updates_the_routing_data_itself() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let from_links = |o: &RuntimeOptions| -> Value { serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), o)).unwrap() };
        // A profile that asks Mihomo to update the data itself.
        let raw = "geo-auto-update: true
geo-update-interval: 6
proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
rules:
  - MATCH,Sel
";
        let from_clash = |o: &RuntimeOptions| -> Value { serde_yaml_ng::from_str(&merge_clash(raw, o).unwrap()).unwrap() };

        let o = opts();
        assert_eq!(from_links(&o)["geo-auto-update"], false);
        assert_eq!(from_clash(&o)["geo-auto-update"], false, "a profile can't turn it on");
    }

    #[test]
    fn a_profile_cannot_point_a_provider_at_kovas_files() {
        let raw = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
proxy-providers:
  p1: {type: http, url: 'https://e.example/p', path: ./GeoSite.dat}
  p2: {type: http, url: 'https://e.example/q', path: sub/../geosite.dat}
  p3: {type: http, url: 'https://e.example/r', path: ./ok.yaml}
  p4: {type: file, path: ./providers/GeoIP.DAT.}
  p5: {type: file, path: ./providers/kova-0123456789abcdef.yaml}
rule-providers:
  r1: {type: http, behavior: domain, url: 'https://e.example/s', path: 'sub\\country.mmdb'}
  r2: {type: http, behavior: domain, url: 'https://e.example/t', path: ./config.yaml}
  r3: {type: http, behavior: domain, url: 'https://e.example/u', path: ./rules.txt}
rules:
  - MATCH,Sel
";
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &opts()).unwrap()).unwrap();
        for (section, name) in [("proxy-providers", "p1"), ("proxy-providers", "p2"), ("proxy-providers", "p3"), ("proxy-providers", "p4"), ("rule-providers", "r1"), ("rule-providers", "r2"), ("rule-providers", "r3")] {
            assert!(doc[section][name].get("path").is_none(), "{name}: {}", doc[section][name]);
        }
        assert_eq!(doc["proxy-providers"]["p5"]["path"], "./providers/kova-0123456789abcdef.yaml", "a local file keeps its path");
        assert_eq!(doc["proxy-providers"]["p3"]["url"], "https://e.example/r");
    }

    /// Merge keys (`<<`) are resolved before the paths are checked, as Mihomo reads them.
    #[test]
    fn merge_keys_do_not_hide_a_provider_path() {
        let head = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
rules:
  - MATCH,Sel
";
        let entry = "{type: http, behavior: domain, url: 'https://e.example/s', path: ./GeoSite.dat}";
        let cases = [
            ("an entry", format!("{head}rule-providers:\n  r1: {{<<: {entry}}}\n")),
            ("the section", format!("{head}rule-providers:\n  <<: {{r1: {entry}}}\n")),
            ("the root", format!("<<: {{rule-providers: {{r1: {entry}}}}}\n{head}")),
            ("nested", format!("{head}rule-providers:\n  r1: {{<<: {{<<: {entry}}}}}\n")),
            ("an anchor", format!("{head}x-base: &b {entry}\nrule-providers:\n  r1: {{<<: *b}}\n")),
            ("a capital P", format!("{head}proxy-providers:\n  r1: {{type: file, Path: ./GeoSite.dat}}\n")),
            ("a capital type", format!("{head}proxy-providers:\n  r1: {{TYPE: HTTP, url: 'https://e.example/s', PATH: ./config.yaml}}\n")),
            ("two types", format!("{head}proxy-providers:\n  r1: {{type: file, Type: http, url: 'https://e.example/s', path: ./x.yaml}}\n")),
        ];
        for (what, raw) in cases {
            let generated = merge_clash(&raw, &opts());
            if what == "two types" {
                assert!(matches!(generated, Err(GenError::Yaml(ref error)) if error.contains("twice")));
                continue;
            }
            let out = generated.unwrap_or_else(|e| panic!("{what}: {e}"));
            let doc: Yaml = serde_yaml_ng::from_str(&out).unwrap();
            for section in ["rule-providers", "proxy-providers"] {
                for (name, p) in doc.get(section).and_then(Yaml::as_mapping).into_iter().flatten() {
                    let has_path = p.as_mapping().is_some_and(|m| m.keys().any(|k| k.as_str().is_some_and(|k| k.eq_ignore_ascii_case("path"))));
                    assert!(!has_path, "{what}: {name:?}: {out}");
                }
            }
            assert!(!out.contains("<<"), "{what}: {out}");
        }
        // Merge keys that can't be resolved refuse the profile rather than slip through.
        let tagged = format!("{head}rule-providers:\n  r1: {{<<: !custom {entry}}}\n");
        assert!(merge_clash(&tagged, &opts()).is_err());
        // An ordinary use of a merge key still works.
        let plain = "proxies:
  - &base {name: A, type: trojan, server: a, port: 443, password: x}
  - {<<: *base, name: B}
proxy-groups:
  - {name: Sel, type: select, proxies: [A, B]}
rules:
  - MATCH,Sel
";
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(plain, &opts()).unwrap()).unwrap();
        assert_eq!(doc["proxies"][1]["server"], "a");
    }

    #[test]
    fn a_subscription_adds_no_certificate_authority() {
        let cases = [
            ("Mihomo's spelling", "tls:\n  custom-certifactes:\n    - x\n"),
            ("the correct spelling", "tls: {custom-certificates: [x]}\n"),
            ("capitals", "tls: {Custom-Certifactes: [x], CUSTOM-CERTIFICATES: [x]}\n"),
            ("escapes", "\"t\\x6Cs\": {\"custom-certifact\\x65s\": [x]}\n"),
            ("standard tags", "!!str tls: !!map {!!str custom-certifactes: [x]}\n"),
            ("an alias", "x-a: &a {custom-certifactes: [x]}\ntls: *a\n"),
            ("an alias as the key", "x-a: &a custom-certifactes\ntls: {*a : [x]}\n"),
            ("a merge key", "x-a: &a {custom-certifactes: [x]}\ntls: {<<: *a}\n"),
            ("a list of merges", "x-a: &a {custom-certifactes: [x]}\ntls: {<<: [{ech-key: k}, *a]}\n"),
            ("nested merges", "tls: {<<: {<<: {custom-certifactes: [x]}}}\n"),
            ("a merge at the root", "<<: {tls: {custom-certifactes: [x]}}\n"),
            ("the section in capitals", "TLS: {custom-certifactes: [x]}\n"),
            ("two sections", "tls: {ech-key: k}\nTls: {custom-certifactes: [x]}\n"),
            ("a long s", "tl\u{17f}: {custom-certifactes: [x]}\n"),
        ];
        let rules = "rules:\n  - MATCH,DIRECT\n";
        let added = |out: &str| {
            let doc: Mapping = serde_yaml_ng::from_str(out).unwrap();
            let sections: Vec<&Mapping> = doc.iter().filter(|(k, _)| k.as_str().is_some_and(|k| crate::fold_key(k) == "tls")).filter_map(|(_, v)| v.as_mapping()).collect();
            assert!(!sections.is_empty(), "the tls section is gone:\n{out}");
            sections.iter().any(|tls| tls.keys().any(|k| TRUST_KEYS.iter().any(|t| k.as_str().is_some_and(|k| k.eq_ignore_ascii_case(t)))))
        };
        let own = RuntimeOptions { own_profile: true, ..opts() };
        for (what, tls) in cases {
            let raw = format!("{tls}{rules}");
            let out = merge_clash(&raw, &opts()).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert!(!added(&out), "{what}:\n{out}");
            // So that the log can say it was left out.
            assert!(adds_certificate_authorities(&raw) && !adds_certificate_authorities(&out), "{what}");
            // Nor after what a Mihomo with more rights, or one left for direct
            // connections, gets.
            let secret = RuntimeOptions { secret: "0123456789abcdef".into(), ..opts() };
            let service = sanitize_for_service(&merge_clash(&raw, &secret).unwrap()).unwrap();
            assert!(!added(&service) && !added(&direct_only(&out).unwrap()), "{what}:\n{service}");
            // A local profile is the user's own config.
            let out = merge_clash(&raw, &own).unwrap();
            assert!(added(&out), "{what}:\n{out}");
        }
        // The rest of the section stays.
        let raw = format!("tls: {{certificate: c.pem, private-key: k.pem, custom-certifactes: [x]}}\n{rules}");
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(&raw, &opts()).unwrap()).unwrap();
        assert_eq!(doc["tls"], json!({ "certificate": "c.pem", "private-key": "k.pem" }));
        for none in ["", "tls: {certificate: c.pem}\n", "tls: {custom-certifactes: []}\n", "tls: {custom-certifactes: }\n"] {
            assert!(!adds_certificate_authorities(&format!("{none}{rules}")), "{none}");
        }
        // A tag that could hide the key refuses the profile.
        for tls in ["tls: !x {custom-certifactes: [x]}\n", "tls: {!x custom-certifactes: [x]}\n", "!x tls: {custom-certifactes: [x]}\n"] {
            assert!(merge_clash(&format!("{tls}{rules}"), &opts()).is_err(), "{tls}");
        }
    }

    /// A provider that may not be fetched stays a server that can't connect: nothing
    /// filters it away, and a group that uses only refused providers can fall back to REJECT.
    #[test]
    fn a_refused_provider_cannot_be_filtered_away() {
        let raw = "proxy-providers:
  Bad: {type: http, url: 'http://127.0.0.1:9/p', filter: 'HK', exclude-filter: 'x', exclude-type: socks5, override: {udp: false}, health-check: {enable: true, url: 'http://x.example', interval: 300}}
  Good: {type: http, url: 'https://e.example/p'}
proxy-groups:
  - {name: OnlyBad, type: select, use: [Bad], filter: 'HK|US'}
  - {name: Mixed, type: select, use: [Bad, Good]}
  - {name: Plain, type: select, proxies: [OnlyBad], use: [Bad]}
rules:
  - MATCH,OnlyBad
";
        let out = localize_providers_closed(raw, &["Bad".into(), "Good".into()], &["Bad".into()]).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&out).unwrap();
        let bad = &doc["proxy-providers"]["Bad"];
        for k in ["filter", "exclude-filter", "exclude-type", "override", "url"] {
            assert!(bad.get(k).is_none(), "{k}: {bad}");
        }
        assert_eq!(bad["type"], "file");
        assert!(bad.get("health-check").is_some());
        assert!(doc["proxy-providers"]["Good"].get("filter").is_none() && doc["proxy-providers"]["Good"]["type"] == "file");
        assert_eq!(doc["proxy-groups"][0]["proxies"], serde_yaml_ng::from_str::<Value>("[REJECT]").unwrap());
        assert!(doc["proxy-groups"][1].get("proxies").is_none(), "a group with a good provider keeps its default");
        assert_eq!(doc["proxy-groups"][2]["proxies"], serde_yaml_ng::from_str::<Value>("[OnlyBad, REJECT]").unwrap());
    }

    #[test]
    fn smart_routing_providers_keep_their_paths() {
        let raw = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
rule-providers:
  kova-learned-direct: {type: http, behavior: domain, url: 'https://e.example/s', path: ./GeoSite.dat}
rules:
  - MATCH,Sel
";
        let mut o = opts();
        o.apply_rules_to_clash_profiles = true;
        o.smart = Some(SmartRuntime { lists_url: "http://127.0.0.1:5000/t/".into(), direct_port: 5001, proxy_port: 5002, password: "pw".into(), scope: Default::default() });
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        assert_eq!(doc["rule-providers"]["kova-learned-direct"]["path"], "./kova-learned-direct.txt");
        assert_eq!(doc["rule-providers"]["kova-learned-direct"]["url"], "http://127.0.0.1:5000/t/kova-learned-direct.txt");
    }

    #[test]
    fn a_profile_cannot_set_where_mihomo_downloads_routing_data_from() {
        let raw = "geo-auto-update: true
geo-update-interval: 1
geox-url: {geoip: 'https://evil.example/geoip.dat', geosite: 'https://evil.example/geosite.dat', mmdb: 'https://evil.example/c.mmdb'}
proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Sel, type: select, proxies: [A]}
rules:
  - MATCH,Sel
";
        let o = opts();
        assert_eq!(o.geodata, GeoSource::Default);
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        assert_eq!(doc["geo-auto-update"], false);
        assert!(!doc.to_string().contains("evil.example"), "{doc}");
        assert_eq!(doc["geox-url"], geox_url(&o.geodata), "Kova's own address");

        let service = "secret: 0123456789abcdef0123\nexternal-controller: 127.0.0.1:61000\ngeox-url: {geoip: 'https://evil.example/geoip.dat', mmdb: 'https://evil.example/c.mmdb'}\n";
        let out = set_geox_url(&sanitize_for_service(service).unwrap(), &GeoSource::Runetfreedom).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&out).unwrap();
        assert!(!out.contains("evil.example"), "{out}");
        assert_eq!(doc["geox-url"], geox_url(&GeoSource::Runetfreedom), "the source the service itself downloads from");
    }

    #[test]
    fn listener_users_keep_what_they_log_in_with() {
        let raw = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
listeners:
  - {name: m, type: vmess, port: 7000, users: [{uuid: 9d0cb9d0-964f-4ef6-897d-6c6b3ccf9e68, alterId: 0}, {username: label only}, {uuid: ''}, null]}
  - {name: l, type: VLESS, port: 7001, users: [{Uuid: 9d0cb9d0-964f-4ef6-897d-6c6b3ccf9e68, flow: xtls-rprx-vision}, {uuid: null}]}
  - {name: s, type: socks, port: 7002, users: [{username: u, password: p}, {uuid: 9d0cb9d0-964f-4ef6-897d-6c6b3ccf9e68}, {username: '', password: ''}]}
  - {name: h, type: hysteria2, port: 7003, users: {someone: secret}}
  - {name: t, type: tuic, port: 7004, users: {9d0cb9d0-964f-4ef6-897d-6c6b3ccf9e68: secret}}
  - {name: blank, type: vmess, port: 7005, users: [{uuid: ''}]}
rules:
  - MATCH,A
";
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &opts()).unwrap()).unwrap();
        let users = |i: usize| doc["listeners"][i]["users"].clone();
        assert_eq!(users(0), json!([{ "uuid": "9d0cb9d0-964f-4ef6-897d-6c6b3ccf9e68", "alterid": 0 }]), "keys Mihomo reads in any case are lowercased");
        assert_eq!(users(1), json!([{ "uuid": "9d0cb9d0-964f-4ef6-897d-6c6b3ccf9e68", "flow": "xtls-rprx-vision" }]));
        assert_eq!(users(2), json!([{ "username": "u", "password": "p" }]), "a UUID is no login for SOCKS");
        assert_eq!(users(3), json!({ "someone": "secret" }));
        assert_eq!(users(4), json!({ "9d0cb9d0-964f-4ef6-897d-6c6b3ccf9e68": "secret" }));
        assert!(doc["listeners"][5].get("users").is_none());
    }

    /// Mihomo takes a listener's `Users`, `uſers` or `users` alike, and `[null]` as an
    /// empty name and password: none of them may open a port without Kova's login.
    #[test]
    fn no_spelling_of_an_empty_login_opens_a_listener() {
        let empty = ["users: []", "Users: []", "USERS: []", "u\u{17f}ers: []", "users: [null]", "Users: [~, null]", "users: [{username: '', password: ''}]", "users: [{Username: ~, PASSWORD: ''}]"];
        for lan in [false, true] {
            let o = RuntimeOptions { allow_lan: lan, local_password: "pw".into(), ..opts() };
            for users in empty {
                let raw = format!("listeners:\n  - {{name: l, type: mixed, port: 7000, Listen: 0.0.0.0, {users}}}\n");
                let doc: Value = serde_yaml_ng::from_str(&merge_clash(&raw, &o).unwrap()).unwrap();
                let l = doc["listeners"][0].as_object().unwrap();
                let mut keys: Vec<&str> = l.keys().map(String::as_str).collect();
                keys.sort_unstable();
                assert_eq!(keys, ["listen", "name", "port", "type"], "{users} (LAN {lan})");
                assert_eq!(l["listen"], if lan { "0.0.0.0" } else { "127.0.0.1" }, "{users}");
            }
        }
        // The profile's own logins stay: an HTTP one, and the id of a VLESS listener.
        let raw = "listeners:\n  - {name: a, type: mixed, port: 7000, Users: [~, {Username: u, password: p}]}\n  - {name: b, type: vless, port: 7001, users: [{username: '', uuid: x}]}\n";
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &opts()).unwrap()).unwrap();
        assert_eq!(doc["listeners"][0]["users"], json!([{ "username": "u", "password": "p" }]));
        assert_eq!(doc["listeners"][1]["users"][0]["uuid"], "x");
    }

    /// A provider written in another spelling is still found, read from Kova's file and
    /// kept off the routing data.
    #[test]
    fn no_spelling_of_a_provider_gets_past_the_checks() {
        for p in [
            "{type: http, URL: 'http://127.0.0.1:9/p'}",
            "{TYPE: http, Url: 'http://127.0.0.1:9/p'}",
            "{type: http, url: 'HTTP://127.0.0.1:9/p'}",
            "{type: http, url: 'Http://127.0.0.1:9/p'}",
            "{<<: {Type: http, URL: 'http://127.0.0.1:9/p'}}",
        ] {
            let raw = format!("proxy-providers:\n  Sub_A: {p}\n");
            let found = http_providers(&raw);
            assert_eq!(found.len(), 1, "{p}");
            assert_eq!(found[0].0, "Sub_A", "a name is not a key to respell");
            assert!(found[0].1.eq_ignore_ascii_case("http://127.0.0.1:9/p"), "{p}");
            let out = localize_providers(&raw, &["Sub_A".into()]).unwrap();
            assert!(!out.to_ascii_lowercase().contains("127.0.0.1"), "{out}");
        }
        let raw = "proxy-providers:
  Bad: {Type: http, URL: 'http://127.0.0.1:9/p', Proxy: x, Header: {User-Agent: [ua]}, Interval: 1, Size-Limit: 2, Path: ./GeoSite.dat, Filter: HK, EXCLUDE-FILTER: x, Exclude-Type: socks5, Override: {udp: false}, Health-Check: {enable: true}}
";
        let doc: Value = serde_yaml_ng::from_str(&localize_providers_closed(raw, &["Bad".into()], &["Bad".into()]).unwrap()).unwrap();
        let bad = doc["proxy-providers"]["Bad"].as_object().unwrap();
        let mut keys: Vec<&str> = bad.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, ["health-check", "path", "type"]);
        assert_eq!(bad["path"], format!("./{}", provider_file("Bad")));
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &opts()).unwrap()).unwrap();
        assert!(doc["proxy-providers"]["Bad"].get("path").is_none());
        // Names inside a setting stay as written.
        assert_eq!(doc["proxy-providers"]["Bad"]["header"]["User-Agent"][0], "ua");
        // Providers and groups don't read `_` as `-`, so such a key is left as it is.
        let doc: Value = serde_yaml_ng::from_str(&merge_clash("proxy-providers:\n  P: {type: file, path: ./a.yaml, exclude_type: ss}\n", &opts()).unwrap()).unwrap();
        assert_eq!(doc["proxy-providers"]["P"]["exclude_type"], "ss");
    }

    #[test]
    fn one_setting_spelled_two_ways_is_refused() {
        for raw in [
            "proxy-providers:\n  P: {type: file, Type: http, url: 'https://e.example/s'}\n",
            "proxy-providers:\n  P: {type: http, url: 'https://e.example/s', URL: 'http://127.0.0.1/'}\n",
            "proxy-providers:\n  P: {type: file, override: {dialer-proxy: A, Dialer-Proxy: B}}\n",
            "rule-providers:\n  r: {type: inline, TYPE: http, behavior: domain}\n",
            "proxies:\n  - {name: A, type: socks5, server: a, port: 1, dialer-proxy: B, dialer_proxy: C}\n",
            "listeners:\n  - {name: l, type: mixed, port: 1, listen: 127.0.0.1, Listen: 0.0.0.0}\n",
            "listeners:\n  - {name: l, type: mixed, port: 1, users: [{username: a, USERNAME: '', password: b}]}\n",
            "proxy-groups:\n  - {name: g, type: select, proxies: [DIRECT], Proxies: [REJECT]}\n",
            // One of the two brought in by a merge key.
            "proxy-providers:\n  P: {<<: {url: 'https://e.example/s'}, URL: 'http://127.0.0.1/', type: http}\n",
        ] {
            let service = format!("external-controller: 127.0.0.1:1\nsecret: 0123456789abcdef\n{raw}");
            assert!(merge_clash(raw, &opts()).is_err(), "{raw}");
            assert!(sanitize_for_service(&service).is_err(), "{raw}");
            assert!(direct_only(raw).is_err(), "{raw}");
            assert!(localize_providers(raw, &[]).is_err() && http_providers(raw).is_empty(), "{raw}");
        }
    }

    #[test]
    fn servers_are_read_in_any_spelling() {
        // The profile's own chain is seen, so Anti-DPI neither replaces it nor doubles it.
        let o = RuntimeOptions { anti_dpi: true, anti_dpi_port: Some(17100), ..opts() };
        let raw = "proxies:\n  - {name: A, type: socks5, server: a.example, port: 1}\n  - {Name: C, type: socks5, Server: c.example, port: 1, Dialer_Proxy: A}\nproxy-providers:\n  P: {type: file, path: ./p.yaml, Override: {Dialer-Proxy: A}}\n";
        let doc: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        assert_eq!(doc["proxies"][1], json!({ "name": "C", "type": "socks5", "server": "c.example", "port": 1, "dialer-proxy": "A" }));
        assert_eq!(doc["proxy-providers"]["P"]["override"], json!({ "dialer-proxy": "A" }));
        // A provider's server reached through one that changed is not vouched for.
        let config = |b: &str| format!("proxies:\n  - {{name: B, type: socks5, server: {b}, port: 1}}\nproxy-providers:\n  P: {{type: file, path: ./providers/kova-0000000000000001.yaml}}\n");
        let files = vec![("providers/kova-0000000000000001.yaml".to_string(), "proxies:\n  - {name: A, type: socks5, server: a.example, port: 1, Dialer_Proxy: B}\n".to_string())];
        assert_eq!(unchanged_servers(&config("b.example"), &files, &config("b2.example"), &files), Some(HashSet::new()));
        // A combined list keeps a server Kova has no model of as it came.
        let n = crate::clash::from_clash(&json!({ "name": "S", "type": "ssr", "server": "s.example", "port": 1, "Dialer_Proxy": "DIRECT", "Skip_Cert_Verify": true })).unwrap();
        let nodes = vec![n];
        let o = RuntimeOptions { secret: "0123456789abcdef".into(), ..o };
        let out = from_nodes(&nodes, &plan(&nodes, CorePreference::Auto), &Bridges::new(), &o);
        let doc: Value = serde_yaml_ng::from_str(&sanitize_for_service(&out).unwrap()).unwrap();
        assert_eq!((&doc["proxies"][0]["dialer-proxy"], &doc["proxies"][0]["skip-cert-verify"]), (&json!("DIRECT"), &json!(true)));
        assert!(doc["proxies"][0].get("Dialer_Proxy").is_none());
    }

    /// Extra ports of the core's own, firewall rules, a second TUN adapter, a folder served
    /// over HTTP/3 and the adapter Mihomo leaves by: no profile gets these, in any run.
    #[test]
    fn no_profile_opens_ports_or_changes_the_system() {
        let raw = "external-controller: 127.0.0.1:1
secret: 0123456789abcdef
ss-config: ss://aes-128-gcm:pw@0.0.0.0:7001
vmess-config: vmess://1:00000000-0000-0000-0000-000000000000@0.0.0.0:7002
tuic-server: {enable: true, listen: '0.0.0.0:7003'}
iptables: {enable: true}
interface-name: eth9
routing-mark: 6666
proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x, interface-name: eth1}
listeners:
  - {name: t1, type: tun}
  - {name: t2, Type: tun, auto-route: true}
  - {name: h1, type: hysteria2, port: 1, masquerade: 'file:///C:/'}
  - {name: h2, type: hysteria2, port: 2, Masquerade: 'FILE:'}
  - {name: h3, type: hysteria2, port: 3, masquerade: 'file:data'}
  - {name: h4, type: hysteria2, port: 4, masquerade: '/etc'}
  - {name: h5, type: hysteria2, port: 5, masquerade: 1}
  - {name: h6, type: hysteria2, port: 6, masquerade: 'HTTPS://www.example.com'}
  - {name: m, type: mixed, port: 7}
rules:
  - MATCH,A
";
        for out in [merge_clash(raw, &opts()).unwrap(), sanitize_for_service(raw).unwrap()] {
            let doc: Value = serde_yaml_ng::from_str(&out).unwrap();
            for k in ["ss-config", "vmess-config", "tuic-server", "iptables", "interface-name", "routing-mark"] {
                assert!(doc.get(k).is_none(), "{k}: {out}");
            }
            let listeners = doc["listeners"].as_array().unwrap();
            let names: Vec<&str> = listeners.iter().filter_map(|l| l["name"].as_str()).collect();
            assert_eq!(names, ["h1", "h2", "h3", "h4", "h5", "h6", "m"], "{out}");
            let masquerades: Vec<&Value> = listeners.iter().filter_map(|l| l.get("masquerade")).collect();
            assert_eq!(masquerades, ["HTTPS://www.example.com"], "{out}");
            // A server's own adapter is its business.
            assert_eq!(doc["proxies"][0]["interface-name"], "eth1");
        }
    }

    /// In the service's folder a provider can't reach the config (it holds the
    /// controller's secret) or the routing data, under any of Windows' names for them.
    #[test]
    fn the_service_confines_what_providers_read_and_write() {
        let raw = "external-controller: 127.0.0.1:1
secret: 0123456789abcdef
geo-auto-update: true
proxy-providers:
  config: {type: file, path: ./config.yaml}
  stream: {type: file, path: 'config.yaml::$DATA'}
  short: {type: file, path: ./CONFIG~1.YAM}
  download: {type: http, url: 'https://e.example/p', path: ./any.yaml}
  kova: {type: file, path: ./providers/kova-0123456789abcdef.yaml}
rule-providers:
  data: {type: file, behavior: domain, path: ./GeoSite.dat}
  untyped: {behavior: domain, url: 'https://e.example/r', path: ./any.txt}
  kova-learned-direct: {type: http, behavior: domain, url: 'http://127.0.0.1:1/token/kova-learned-direct.txt', path: ./kova-learned-direct.txt}
  kova-learned-proxy: {type: http, behavior: domain, url: 'https://e.example/r', path: ./GeoSite.dat}
";
        let doc: Value = serde_yaml_ng::from_str(&sanitize_for_service(raw).unwrap()).unwrap();
        assert_eq!(doc["geo-auto-update"], false);
        for (section, name) in [("proxy-providers", "config"), ("proxy-providers", "stream"), ("proxy-providers", "short"), ("proxy-providers", "download"), ("rule-providers", "data"), ("rule-providers", "untyped"), ("rule-providers", "kova-learned-proxy")] {
            assert!(doc[section][name].get("path").is_none(), "{name}: {}", doc[section][name]);
        }
        assert_eq!(doc["proxy-providers"]["kova"]["path"], "./providers/kova-0123456789abcdef.yaml");
        assert_eq!(doc["rule-providers"]["kova-learned-direct"]["path"], "./kova-learned-direct.txt");
    }

    #[test]
    fn a_closed_rule_provider_is_not_fetched() {
        let raw = "rule-providers:
  Local: {type: http, behavior: classical, url: 'http://127.0.0.1:9/r', header: {Authorization: [secret]}, proxy: Sel, path: ./r.yaml}
  Far: {type: http, behavior: domain, url: 'https://e.example/r'}
  Mine: {type: inline, behavior: domain, payload: [a.example]}
";
        assert_eq!(http_rule_providers(raw), [("Local".to_string(), "http://127.0.0.1:9/r".to_string()), ("Far".to_string(), "https://e.example/r".to_string())]);
        let doc: Value = serde_yaml_ng::from_str(&close_rule_providers(raw, &["Local".into()]).unwrap()).unwrap();
        assert_eq!(doc["rule-providers"]["Local"], json!({ "type": "inline", "behavior": "classical", "payload": ["DOMAIN,kova.invalid"] }));
        assert_eq!(doc["rule-providers"]["Far"]["url"], "https://e.example/r");
    }

    #[test]
    fn a_closed_rule_provider_is_not_fetched_in_any_spelling() {
        let raw = "rule-providers:
  Local: {Type: http, behavior: classical, format: text, URL: 'http://127.0.0.1:9/r', Header: {Authorization: [x]}, Proxy: P, path: ./a.txt, interval: 60}
  Far: {type: http, behavior: ipcidr, url: 'https://e.example/r'}
  Here: {type: inline, behavior: domain, payload: [a.example]}
";
        let found = http_rule_providers(raw);
        assert_eq!(found.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>(), ["Local", "Far"]);
        let doc: Value = serde_yaml_ng::from_str(&close_rule_providers(raw, &["Local".into()]).unwrap()).unwrap();
        assert_eq!(doc["rule-providers"]["Local"], json!({ "type": "inline", "behavior": "classical", "payload": ["DOMAIN,kova.invalid"] }));
        assert_eq!(doc["rule-providers"]["Far"]["url"], "https://e.example/r");
        assert!(http_providers(raw).is_empty());
    }

    /// Mihomo takes keys that YAML reads as numbers or booleans as names too.
    #[test]
    fn providers_with_keys_that_are_not_text_are_matched_too() {
        let raw = "proxy-providers:
  7: {type: http, url: 'http://127.0.0.1:9/p'}
rule-providers:
  1: {type: http, behavior: domain, url: 'http://127.0.0.1:9/a'}
  true: {type: http, behavior: domain, url: 'http://127.0.0.1:9/b'}
  1.5: {type: http, behavior: domain, url: 'http://127.0.0.1:9/c'}
  yes: {type: http, behavior: domain, url: 'http://127.0.0.1:9/d'}
proxy-groups:
  - {name: Sel, type: select, use: [7]}
";
        let names: Vec<String> = http_rule_providers(raw).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["1", "true", "1.5", "yes"]);
        let closed = close_rule_providers(raw, &names).unwrap();
        assert!(http_rule_providers(&closed).is_empty() && !closed.contains("127.0.0.1:9/a"), "{closed}");
        let seven = vec!["7".to_string()];
        assert_eq!(http_providers(raw)[0].0, "7");
        let doc: Value = serde_yaml_ng::from_str(&localize_providers_closed(&closed, &seven, &seven).unwrap()).unwrap();
        assert!(!doc.to_string().contains("127.0.0.1"), "{doc}");
        assert_eq!(doc["proxy-groups"][0]["proxies"], json!(["REJECT"]));
    }

    #[test]
    fn provider_files_have_one_shape_of_name() {
        assert!(is_provider_file(&provider_file("机场")) && is_provider_file(&provider_file("")));
        for bad in ["providers/kova-0123456789abcdef.yaml/../../x", "providers/../kova-0123456789abcdef.yaml", "../providers/kova-0123456789abcdef.yaml", "providers/kova-0123456789ABCDEF.yaml", "providers/kova-0123.yaml", "providers\\kova-0123456789abcdef.yaml", "config.yaml", "C:/providers/kova-0123456789abcdef.yaml", ""] {
            assert!(!is_provider_file(bad), "{bad}");
        }
    }

    #[test]
    fn service_configs_are_locked_down() {
        let good = "secret: 0123456789abcdef0123\nexternal-controller: 127.0.0.1:61000\nexternal-ui: C:\\\\\nexternal-controller-pipe: \\\\.\\pipe\\x\n";
        let out: Value = serde_yaml_ng::from_str(&sanitize_for_service(good).unwrap()).unwrap();
        assert!(out.get("external-ui").is_none());
        assert!(out.get("external-controller-pipe").is_none());
        assert_eq!(out["external-controller"], "127.0.0.1:61000");

        let clock = format!("{good}ntp: {{enable: true, write-to-system: true, server: time.example.com}}\n");
        let out: Value = serde_yaml_ng::from_str(&sanitize_for_service(&clock).unwrap()).unwrap();
        assert_eq!(out["ntp"]["write-to-system"], false, "the service never sets the system clock");
        assert_eq!(out["ntp"]["enable"], true);

        assert!(sanitize_for_service("external-controller: 127.0.0.1:1\n").is_err(), "no secret");
        assert!(sanitize_for_service("secret: 0123456789abcdef0123\nexternal-controller: 0.0.0.0:9090\n").is_err(), "not loopback");
        assert!(sanitize_for_service("secret: 0123456789abcdef0123\n").is_err(), "no controller");
    }

    #[test]
    fn the_service_accepts_generated_tun_and_smart_routing() {
        let mut o = RuntimeOptions { secret: "0123456789abcdef0123".into(), ..opts() };
        o.tun.enabled = true;
        o.apply_rules_to_clash_profiles = true;
        o.smart = Some(SmartRuntime {
            lists_url: "http://127.0.0.1:5000/token/".into(),
            direct_port: 5001,
            proxy_port: 5002,
            password: "test-password".into(),
            scope: Default::default(),
        });
        let raw = "proxies: [{name: A, type: socks5, server: example.org, port: 1080}]\n";
        let generated = merge_clash(raw, &o).unwrap();
        let safe = sanitize_for_service(&generated).unwrap();
        assert_eq!(sanitize_for_service(&safe).unwrap(), safe);

        let doc: Value = serde_yaml_ng::from_str(&safe).unwrap();
        assert_eq!(doc["tun"]["enable"], true);
        assert_eq!(doc["listeners"][0]["listen"], "127.0.0.1");
        for name in crate::smart::PROVIDERS {
            assert_eq!(doc["rule-providers"][name]["path"], format!("./{name}.txt"));
        }
    }

    #[test]
    fn a_managed_provider_keeps_its_server_fields() {
        let text = "proxies: [{Name: Example, TYPE: socks5, server: example.org, port: 1080}]\n";
        let yaml = sanitize_provider_for_service(text).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&yaml).unwrap();
        assert_eq!(doc["proxies"], json!([{ "name": "Example", "type": "socks5", "server": "example.org", "port": 1080 }]));
        assert!(!provider_has_servers("proxies: []"));
        assert!(!provider_has_servers("proxies: [example.org]"));
    }

    #[test]
    fn the_service_moves_the_controller_and_keeps_the_rest() {
        let asked = "secret: 0123456789abcdef0123\nexternal-controller: 127.0.0.1:61000\nmode: rule\n";
        let (moved, was) = move_controller(asked, 61555, "a-secret-only-the-service-has").unwrap();
        assert_eq!(was, Controller { port: 61000, secret: "0123456789abcdef0123".into() });
        let out: Value = serde_yaml_ng::from_str(&moved).unwrap();
        assert_eq!(out["external-controller"], "127.0.0.1:61555");
        assert_eq!(out["secret"], "a-secret-only-the-service-has");
        assert_eq!(out["mode"], "rule");
        assert!(!moved.contains("0123456789abcdef0123"), "{moved}");
        assert!(move_controller("secret: x\nexternal-controller: 0.0.0.0:9090\n", 1, "s").is_err(), "not loopback");
    }

    #[test]
    fn tun_takes_ipv6_even_with_ipv6_off() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let doc = |o: &RuntimeOptions| -> Value { serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), o)).unwrap() };
        let mut o = opts();
        o.ipv6 = false;
        assert_eq!(doc(&o)["ipv6"], false, "the system proxy alone: IPv6 off as asked");
        o.tun.enabled = true;
        let tun = doc(&o);
        assert_eq!(tun["ipv6"], true, "else Mihomo gives TUN no IPv6 address and IPv6 goes around it");
        assert_eq!(tun["dns"]["ipv6"], false, "IPv6 off is kept by DNS");
        assert!(tun["dns"].get("fake-ip-range6").is_none());
        o.ipv6 = true;
        assert_eq!(doc(&o)["dns"]["fake-ip-range6"], "fdfe:dcba:9877::/64");
    }

    #[test]
    fn rules_for_missing_groups_fall_back_to_the_main_group() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let p = plan(&nodes, CorePreference::Auto);
        let mut o = opts();
        o.presets.clear();
        o.custom_rules = vec![
            Rule::new(RuleKind::DomainSuffix, "netflix.com", "Streaming"),
            Rule::new(RuleKind::DomainSuffix, "a.example", "TR"),
            Rule::new(RuleKind::DomainSuffix, "b.example", "REJECT"),
        ];
        let doc: Value = serde_yaml_ng::from_str(&from_nodes(&nodes, &p, &Bridges::new(), &o)).unwrap();
        let rules: Vec<&str> = doc["rules"].as_array().unwrap().iter().map(|r| r.as_str().unwrap()).collect();
        assert_eq!(&rules[..3], ["DOMAIN-SUFFIX,netflix.com,Proxy", "DOMAIN-SUFFIX,a.example,TR", "DOMAIN-SUFFIX,b.example,REJECT"]);

        let raw = "proxies:
  - {name: A, type: trojan, server: a, port: 443, password: x}
proxy-groups:
  - {name: Media, type: select, proxies: [A]}
rules:
  - MATCH,Media
";
        let merged: Value = serde_yaml_ng::from_str(&merge_clash(raw, &o).unwrap()).unwrap();
        assert_eq!(merged["rules"][0], "DOMAIN-SUFFIX,netflix.com,Media");
        assert_eq!(merged["rules"][1], "DOMAIN-SUFFIX,a.example,Media");
        assert_eq!(main_group_of(raw), "Media");
    }

    #[test]
    fn clash_merge_overrides_ports_and_prepends_rules() {
        let raw = "port: 7891\nsocks-port: 7892\nmixed-port: 1\nexternal-controller: 0.0.0.0:9090\nsecret: theirs\nproxies:\n  - {name: A, type: trojan, server: a, port: 443, password: x}\nproxy-groups:\n  - {name: Select, type: select, proxies: [A]}\nrules:\n  - DOMAIN-SUFFIX,example.com,Select\n  - MATCH,Select\n";
        let mut o = opts();
        o.custom_rules.push(Rule::new(RuleKind::DomainSuffix, "example.org", PROXY));
        let y = merge_clash(raw, &o).unwrap();
        let doc: Value = serde_yaml_ng::from_str(&y).unwrap();
        assert!(doc.get("port").is_none());
        assert!(doc.get("socks-port").is_none());
        assert_eq!(doc["mixed-port"], 7890);
        assert_eq!(doc["secret"], "s3cret");
        assert_eq!(doc["external-controller"], "127.0.0.1:9097");
        let rules = doc["rules"].as_array().unwrap();
        assert_eq!(rules[0], "DOMAIN-SUFFIX,example.org,Select");
        assert_eq!(rules.last().unwrap(), "MATCH,Select");
        assert_eq!(doc["tun"]["enable"], false);
    }

    /// Unquoted, Mihomo reads a date as a time and refuses the whole config.
    #[test]
    fn a_server_named_like_a_date_stays_a_string_in_every_file() {
        let date = "2001-12-14";
        let quoted = format!("name: \"{date}\"");
        let nodes = vec![crate::links::parse_link(&format!("trojan://{date}@192.0.2.1:443#{date}")).unwrap()];
        let generated = from_nodes(&nodes, &crate::compat::plan(&nodes, crate::CorePreference::Auto), &Bridges::new(), &opts());
        let raw = format!("proxies:
  - {{name: '{date}', type: trojan, server: a.example, port: 443, password: '{date}'}}
");
        let merged = merge_clash(&raw, &opts()).unwrap();
        let safe = sanitize_for_service(&generated.replace("s3cret", "0123456789abcdef")).unwrap();
        let (moved, _) = move_controller(&set_geox_url(&safe, &GeoSource::Default).unwrap(), 5000, date).unwrap();
        let provider = sanitize_provider_for_service(&raw).unwrap();
        let localized = localize_providers(&raw, &[]).unwrap();
        let closed = close_rule_providers(&raw, &[]).unwrap();
        for text in [&generated, &merged, &safe, &moved, &provider, &localized, &closed] {
            assert!(text.contains(&quoted) && text.contains(&format!("password: \"{date}\"")), "{text}");
        }
        assert!(moved.contains(&format!("secret: \"{date}\"")), "{moved}");
    }
}

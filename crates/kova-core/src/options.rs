//! Settings that shape the generated core configs, and the routing building blocks.

use std::net::IpAddr;

use serde::{Deserialize, Serialize};

use crate::lookup::Owner;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Mode {
    #[default]
    Rule,
    Global,
    Direct,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    #[default]
    Info,
    Warning,
    Error,
    Silent,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TunStack {
    #[default]
    Mixed,
    System,
    Gvisor,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TunOptions {
    pub enabled: bool,
    pub stack: TunStack,
    pub auto_route: bool,
    pub strict_route: bool,
    pub mtu: u16,
}

impl Default for TunOptions {
    fn default() -> Self {
        Self { enabled: false, stack: TunStack::Mixed, auto_route: true, strict_route: true, mtu: 9000 }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct DnsOptions {
    pub fake_ip: bool,
    /// Resolvers for proxied traffic. DoH/DoT URLs or plain IPs.
    pub nameservers: Vec<String>,
    /// Resolvers for direct traffic and for proxy server hostnames.
    pub direct_nameservers: Vec<String>,
    /// Replace the DNS section of imported Clash profiles with ours.
    pub override_profile: bool,
}

impl Default for DnsOptions {
    fn default() -> Self {
        Self {
            fake_ip: true,
            nameservers: vec!["https://1.1.1.1/dns-query".into(), "https://dns.google/dns-query".into()],
            direct_nameservers: vec!["https://common.dot.dns.yandex.net/dns-query".into(), "77.88.8.8".into()],
            override_profile: false,
        }
    }
}

/// One-click routing additions shown on the Rules page.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Preset {
    BlockAds,
    DirectRu,
    DirectCn,
    DirectIr,
    /// Only sites blocked in Russia go through the proxy; everything else is direct.
    /// Needs the `ru-blocked` lists from runetfreedom's geodata.
    ProxyBlockedRu,
}

impl Preset {
    /// Evaluation order. Blocked-site rules come first so a blocked `.ru` domain is not
    /// sent direct by the Russian preset.
    pub const ALL: [Preset; 5] = [Preset::ProxyBlockedRu, Preset::DirectRu, Preset::BlockAds, Preset::DirectCn, Preset::DirectIr];

    pub fn rules(self) -> Vec<Rule> {
        use RuleKind::*;
        let r = |k, v: &str, t: &str| Rule::new(k, v, t);
        match self {
            Preset::BlockAds => vec![r(Geosite, "category-ads-all", "REJECT")],
            Preset::DirectRu => vec![
                r(DomainSuffix, "ru", "DIRECT"),
                r(DomainSuffix, "xn--p1ai", "DIRECT"),
                r(DomainSuffix, "su", "DIRECT"),
                r(Geosite, "category-ru", "DIRECT"),
                r(Geoip, "RU", "DIRECT"),
            ],
            Preset::DirectCn => vec![r(Geosite, "cn", "DIRECT"), r(Geoip, "CN", "DIRECT")],
            Preset::DirectIr => vec![r(DomainSuffix, "ir", "DIRECT"), r(Geosite, "category-ir", "DIRECT"), r(Geoip, "IR", "DIRECT")],
            Preset::ProxyBlockedRu => vec![r(Geosite, "ru-blocked", PROXY), r(Geoip, "ru-blocked", PROXY)],
        }
    }

    /// Geosite and GeoIP categories this preset needs in the geodata files.
    pub fn needs(self) -> (&'static [&'static str], &'static [&'static str]) {
        match self {
            Preset::BlockAds => (&["category-ads-all"], &[]),
            Preset::DirectRu => (&["category-ru"], &["ru"]),
            Preset::DirectCn => (&["cn"], &["cn"]),
            Preset::DirectIr => (&["category-ir"], &["ir"]),
            Preset::ProxyBlockedRu => (&["ru-blocked"], &["ru-blocked"]),
        }
    }

    /// Geosite categories whose domains should be resolved by the direct resolvers.
    pub fn direct_geosites(self) -> &'static [&'static str] {
        match self {
            Preset::DirectRu => &["category-ru"],
            Preset::DirectCn => &["cn"],
            Preset::DirectIr => &["category-ir"],
            Preset::BlockAds | Preset::ProxyBlockedRu => &[],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RuleKind {
    Domain,
    DomainSuffix,
    DomainKeyword,
    Geosite,
    Geoip,
    IpCidr,
    ProcessName,
    Match,
}

impl RuleKind {
    /// The name Mihomo gives this kind of rule in its logs.
    pub fn mihomo_name(self) -> &'static str {
        match self {
            RuleKind::Domain => "Domain",
            RuleKind::DomainSuffix => "DomainSuffix",
            RuleKind::DomainKeyword => "DomainKeyword",
            RuleKind::Geosite => "GeoSite",
            RuleKind::Geoip => "GeoIP",
            RuleKind::IpCidr => "IPCIDR",
            RuleKind::ProcessName => "ProcessName",
            RuleKind::Match => "Match",
        }
    }

    pub fn clash(self) -> &'static str {
        match self {
            RuleKind::Domain => "DOMAIN",
            RuleKind::DomainSuffix => "DOMAIN-SUFFIX",
            RuleKind::DomainKeyword => "DOMAIN-KEYWORD",
            RuleKind::Geosite => "GEOSITE",
            RuleKind::Geoip => "GEOIP",
            RuleKind::IpCidr => "IP-CIDR",
            RuleKind::ProcessName => "PROCESS-NAME",
            RuleKind::Match => "MATCH",
        }
    }
}

/// A routing rule. `target` is a built-in target, a group/node name, or a country.
/// [`PROXY`] is the main group and the fallback for a specific server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rule {
    pub kind: RuleKind,
    #[serde(default)]
    pub value: String,
    pub target: String,
    /// An explicit [server selection](crate::rule_target), stored with `target` set to [`PROXY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server: Option<String>,
    /// Switched off: kept in the settings, but left out of every config. Settings written
    /// before this field existed load with the rule on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub disabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
}

pub(crate) fn ip_prefix(value: &str) -> Option<(IpAddr, u8)> {
    let (ip, len) = value.trim().split_once('/')?;
    Some((ip.parse().ok()?, len.parse().ok()?))
}

/// Both cores compare mapped destinations as IPv4. A prefix inside the mapped
/// IPv6 range can be written as IPv4 with the same host bits and coverage.
pub(crate) fn mapped_ipv4_cidr(value: &str) -> Option<String> {
    let (IpAddr::V6(ip), len @ 96..=128) = ip_prefix(value)? else { return None };
    let ip = ip.to_ipv4_mapped()?;
    Some(format!("{ip}/{}", len - 96))
}

/// Letter by letter, as Go does. Whole-string folding could end a Greek word with ς.
fn mihomo_lowercase(value: &str) -> String {
    value.chars().filter_map(|c| c.to_lowercase().next()).collect()
}

/// Targets every config understands, whatever its groups.
const BUILTIN_TARGETS: &[&str] = &["DIRECT", "REJECT", "REJECT-DROP", "PASS", PROXY];

impl Rule {
    pub fn new(kind: RuleKind, value: impl Into<String>, target: impl Into<String>) -> Self {
        Self { kind, value: value.into(), target: target.into(), server: None, disabled: false, note: None, group: None }
    }

    /// Whether these are the same rule for routing and validation.
    pub fn same_route(&self, other: &Self) -> bool {
        self.kind == other.kind && self.value == other.value && self.target == other.target && self.server == other.server && self.disabled == other.disabled
    }

    /// This rule with its target replaced by [`PROXY`] when `exists` doesn't know it.
    /// Rules are stored globally but groups belong to a profile; a rule written for
    /// another profile's group must not make this profile's config invalid.
    pub fn retargeted(&self, exists: impl Fn(&str) -> bool) -> Rule {
        if BUILTIN_TARGETS.contains(&self.target.as_str()) || exists(&self.target) {
            self.clone()
        } else {
            Rule { target: PROXY.into(), ..self.clone() }
        }
    }

    /// What to fix before enabling a new or edited rule.
    pub fn problem(&self) -> Option<&'static str> {
        if let Some(why) = self.saved_problem() {
            return Some(why);
        }
        match self.kind {
            RuleKind::Domain | RuleKind::DomainSuffix if self.ascii_domain().is_none() => {
                Some("enter a valid domain name or its ASCII punycode spelling")
            }
            RuleKind::IpCidr if matches!(ip_prefix(&self.value), Some((IpAddr::V6(ip), 0..=95)) if ip.to_ipv4_mapped().is_some()) => {
                Some("use /96 through /128 for an IPv4-mapped range, or enter the IPv4 or IPv6 network address explicitly")
            }
            _ => None,
        }
    }

    /// Syntax accepted by older Kova versions, also used to validate restored rules.
    pub fn saved_problem(&self) -> Option<&'static str> {
        let v = self.value.trim();
        if self.kind == RuleKind::Match {
            return None;
        }
        if v.is_empty() {
            return Some("it has no value");
        }
        if v.contains([',', '\n', '\r']) {
            return Some("a value can't contain a comma or a line break");
        }
        if self.kind == RuleKind::IpCidr {
            // Mihomo refuses a length with a leading zero or a sign (`/08`, `/+8`).
            let ok = v.split_once('/').is_some_and(|(ip, len)| match (ip.parse::<IpAddr>(), len.parse::<u8>().ok().filter(|l| l.to_string() == len)) {
                (Ok(IpAddr::V4(_)), Some(l)) => l <= 32,
                (Ok(IpAddr::V6(_)), Some(l)) => l <= 128,
                _ => false,
            });
            if !ok {
                return Some("an address range looks like 10.0.0.0/8 or 203.0.113.7/32");
            }
        }
        if v.contains(char::is_whitespace) && self.kind != RuleKind::ProcessName {
            return Some("a value can't contain spaces");
        }
        None
    }

    /// This rule with the length of its address range written plainly. Kova used to take
    /// `/032` and `/+8`, and Mihomo refuses the whole config for either.
    pub fn with_plain_length(&self) -> Rule {
        if self.kind == RuleKind::IpCidr
            && let Some((ip, len)) = self.value.trim().split_once('/')
            && let Ok(len) = len.parse::<u8>()
        {
            return Rule { value: format!("{ip}/{len}"), ..self.clone() };
        }
        self.clone()
    }

    fn ascii_domain(&self) -> Option<String> {
        let value = self.value.trim();
        if value.is_empty() {
            return None;
        }
        let ascii = idna::domain_to_ascii(value).ok()?;
        // Keep ASCII literals and the dots that constrain their match. For Unicode
        // input, reject mappings to non-domain syntax, such as a fullwidth comma.
        if value.is_ascii() {
            return Some(ascii);
        }
        // The literal is also an operand of Mihomo's OR rule.
        if value.contains(['(', ')', ',']) {
            return None;
        }
        let name = ascii.strip_prefix('.').unwrap_or(&ascii);
        let name = name.strip_suffix('.').unwrap_or(name);
        crate::smart::is_dns_name(name).then_some(ascii)
    }

    /// Add the wire spelling of a Unicode rule alongside its literal spelling.
    pub(crate) fn idna_alternative(&self) -> Option<String> {
        let value = self.value.as_str();
        let literal = value.trim();
        if literal.is_ascii() {
            return None;
        }
        let ascii = self.ascii_domain()?;
        let start = value.len() - value.trim_start().len();
        let end = start + literal.len();
        // Xray treats surrounding whitespace as literal, while Mihomo trims it.
        Some(format!("{}{ascii}{}", &value[..start], &value[end..]))
    }

    fn mihomo_domain_or_payload(&self) -> Option<String> {
        if !matches!(self.kind, RuleKind::Domain | RuleKind::DomainSuffix) {
            return None;
        }
        let alt = self.idna_alternative()?;
        let kind = self.kind.mihomo_name();
        let literal = mihomo_lowercase(self.value.trim());
        Some(format!("(({kind},{literal}) || ({kind},{}))", alt.trim()))
    }

    /// Check the controller line at this rule's expected position.
    pub fn matches_mihomo_rule(&self, kind: &str, payload: &str) -> bool {
        match self.mihomo_domain_or_payload() {
            Some(expected) => kind == "OR" && payload == expected,
            None => kind == self.kind.mihomo_name(),
        }
    }

    pub fn to_clash(&self, proxy_group: &str) -> String {
        let country = self.target.strip_prefix(COUNTRY).map(country_group);
        let target = if self.target == PROXY { proxy_group } else { country.as_deref().unwrap_or(&self.target) };
        match self.kind {
            RuleKind::Match => format!("MATCH,{target}"),
            RuleKind::IpCidr => {
                let mapped = mapped_ipv4_cidr(&self.value);
                let value = mapped.as_deref().unwrap_or(&self.value);
                format!("IP-CIDR,{value},{target},no-resolve")
            }
            k @ (RuleKind::Domain | RuleKind::DomainSuffix) => {
                let kind = k.clash();
                if let Some(alt) = self.idna_alternative() {
                    let literal = self.value.trim();
                    format!("OR,(({kind},{literal}),({kind},{})),{target}", alt.trim())
                } else {
                    format!("{kind},{},{target}", self.value)
                }
            }
            k => format!("{},{},{target}", k.clash(), self.value),
        }
    }

    /// The [`rule_key`](crate::smart::rule_key) Mihomo logs this rule under. Mihomo
    /// trims the value and lowercases domain and GeoIP literals. It formats IPv6
    /// addresses while keeping bits past the prefix. GeoSite lists and program
    /// names keep their case.
    pub fn log_key(&self) -> String {
        let v = self.value.trim();
        if let Some(payload) = self.mihomo_domain_or_payload() {
            return crate::smart::rule_key("OR", &payload);
        }
        let payload = match self.kind {
            RuleKind::Match => String::new(),
            RuleKind::Domain | RuleKind::DomainSuffix | RuleKind::DomainKeyword | RuleKind::Geoip => mihomo_lowercase(v),
            RuleKind::IpCidr => mapped_ipv4_cidr(v).unwrap_or_else(|| match ip_prefix(v) {
                Some((ip, len)) => format!("{ip}/{len}"),
                _ => v.into(),
            }),
            RuleKind::Geosite | RuleKind::ProcessName => v.into(),
        };
        crate::smart::rule_key(self.kind.mihomo_name(), &payload)
    }
}

/// Where the GeoIP / GeoSite databases come from. Both cores read the v2ray `.dat` format.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum GeoSource {
    /// MetaCubeX meta-rules-dat: v2fly categories plus every country.
    #[default]
    Default,
    /// runetfreedom/russia-v2ray-rules-dat: the default set plus Russian block lists
    /// (`ru-blocked`, `ru-available-only-inside`, ...). Updated every few hours.
    Runetfreedom,
    /// Any pair of direct download URLs.
    Custom { geoip: String, geosite: String },
}

impl GeoSource {
    /// Download URLs for `geoip.dat` and `geosite.dat`.
    pub fn urls(&self) -> (String, String) {
        let gh = |repo: &str, tag: &str| {
            (format!("https://github.com/{repo}/releases/{tag}/geoip.dat"), format!("https://github.com/{repo}/releases/{tag}/geosite.dat"))
        };
        match self {
            GeoSource::Default => gh("MetaCubeX/meta-rules-dat", "download/latest"),
            GeoSource::Runetfreedom => gh("runetfreedom/russia-v2ray-rules-dat", "latest/download"),
            GeoSource::Custom { geoip, geosite } => (geoip.trim().to_string(), geosite.trim().to_string()),
        }
    }

    /// GitHub API URL of the release that publishes the files with SHA-256 digests.
    /// `None` for custom sources, which can't be verified.
    pub fn release_api(&self) -> Option<&'static str> {
        match self {
            // MetaCubeX re-publishes a release literally tagged `latest`.
            GeoSource::Default => Some("https://api.github.com/repos/MetaCubeX/meta-rules-dat/releases/tags/latest"),
            GeoSource::Runetfreedom => Some("https://api.github.com/repos/runetfreedom/russia-v2ray-rules-dat/releases/latest"),
            GeoSource::Custom { .. } => None,
        }
    }

    /// Short stable id, used to notice that a cached copy came from another source.
    pub fn id(&self) -> String {
        match self {
            GeoSource::Default => "default".into(),
            GeoSource::Runetfreedom => "runetfreedom".into(),
            GeoSource::Custom { geoip, geosite } => {
                use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
                use sha2::{Digest, Sha256};

                // The service's markers are readable by other accounts. Keep signed
                // URLs out of them, and distinguish pairs containing a literal '|'.
                let mut hash = Sha256::new();
                hash.update((geoip.len() as u64).to_le_bytes());
                hash.update(geoip.as_bytes());
                hash.update(geosite.as_bytes());
                format!("custom:sha256:{}", URL_SAFE_NO_PAD.encode(hash.finalize()))
            }
        }
    }
}

/// Names of the groups Kova generates for link-based profiles.
pub const PROXY: &str = "Proxy";
/// A rule target `country:US` sends traffic through the fastest of the profile's servers
/// in that country; without any, through the main group.
pub const COUNTRY: &str = "country:";

/// The group Kova makes for a country target: "US · fastest". No flag emoji, which
/// Windows draws as two letters.
pub fn country_group(code: &str) -> String {
    format!("{code} · fastest")
}

/// Country names servers are often called by, in English and Russian (as in the UI).
const COUNTRY_NAMES: &[(&str, &str)] = &[
    ("netherlands", "NL"), ("нидерланды", "NL"), ("germany", "DE"), ("германия", "DE"), ("finland", "FI"), ("финляндия", "FI"),
    ("poland", "PL"), ("польша", "PL"), ("sweden", "SE"), ("швеция", "SE"), ("united kingdom", "GB"), ("britain", "GB"), ("великобритания", "GB"),
    ("turkey", "TR"), ("türkiye", "TR"), ("турция", "TR"), ("united states", "US"), ("usa", "US"), ("сша", "US"), ("japan", "JP"), ("япония", "JP"),
    ("singapore", "SG"), ("сингапур", "SG"), ("france", "FR"), ("франция", "FR"), ("estonia", "EE"), ("эстония", "EE"), ("latvia", "LV"), ("латвия", "LV"),
    ("lithuania", "LT"), ("литва", "LT"), ("kazakhstan", "KZ"), ("казахстан", "KZ"), ("russia", "RU"), ("россия", "RU"), ("canada", "CA"), ("канада", "CA"),
    ("switzerland", "CH"), ("швейцария", "CH"), ("austria", "AT"), ("австрия", "AT"), ("hong kong", "HK"), ("гонконг", "HK"),
];

/// Patterns for Mihomo's `exclude-filter` matching server names the way [`country_of`]
/// tells their country: the flag, a leading code, or a country name. One per country,
/// separated by a backtick as Mihomo reads them.
pub fn country_filter(codes: &[String]) -> String {
    codes
        .iter()
        .filter(|c| c.len() == 2 && c.chars().all(|c| c.is_ascii_alphabetic()))
        .map(|c| {
            let c = c.to_ascii_uppercase();
            let flag: String = c.bytes().filter_map(|b| char::from_u32(0x1F1E6 + (b - b'A') as u32)).collect();
            let mut p = format!(r"{flag}|^\s*{c}(?:[\s\d\-_|·.]|$)");
            let names: Vec<&str> = COUNTRY_NAMES.iter().filter(|(_, v)| *v == c).map(|(k, _)| *k).collect();
            if !names.is_empty() {
                p.push_str(&format!(r"|(?:^|[^\p{{L}}])(?i:{})(?:[^\p{{L}}]|$)", names.join("|")));
            }
            p
        })
        .collect::<Vec<_>>()
        .join("`")
}

/// A server's country from its name: a flag emoji (🇳🇱), a leading code ("NL Amsterdam",
/// "NL-01") or a country name. Matches `countryCode` in the UI.
pub fn country_of(name: &str) -> Option<String> {
    let flag: Vec<u32> = name.chars().map(|c| c as u32).filter(|c| (0x1F1E6..=0x1F1FF).contains(c)).collect();
    if flag.len() >= 2 {
        return Some(flag[..2].iter().map(|c| char::from(b'A' + (c - 0x1F1E6) as u8)).collect());
    }
    let t = name.trim();
    let lead: String = t.chars().take(2).collect();
    let next = t.chars().nth(2);
    if lead.chars().count() == 2 && lead.chars().all(|c| c.is_ascii_uppercase()) && next.is_none_or(|c| c.is_whitespace() || c.is_ascii_digit() || "-_|·.".contains(c)) {
        return Some(lead);
    }
    let lower = name.to_lowercase();
    COUNTRY_NAMES.iter().find(|(k, _)| lower.match_indices(*k).any(|(i, _)| {
        !lower[..i].ends_with(char::is_alphabetic) && !lower[i + k.len()..].starts_with(char::is_alphabetic)
    })).map(|(_, v)| v.to_string())
}

/// Where the traffic of known torrent clients goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TorrentRoute {
    Proxy,
    Direct,
    Block,
}

impl TorrentRoute {
    /// The rule target this choice stands for.
    pub fn target(self) -> &'static str {
        match self {
            TorrentRoute::Proxy => PROXY,
            TorrentRoute::Direct => "DIRECT",
            TorrentRoute::Block => "REJECT",
        }
    }
}

/// Process names of common torrent clients, in their Windows and Unix spellings. Rules
/// match the whole name, so each spelling is listed.
pub const TORRENT_CLIENTS: &[&str] = &[
    "qbittorrent.exe", "qbittorrent", "qbittorrent-nox", "utorrent.exe", "utorrent", "bittorrent.exe", "bittorrent",
    "bitcomet.exe", "bitcomet", "transmission-qt.exe", "transmission-qt", "transmission-gtk", "transmission-daemon",
    "transmission-daemon.exe", "deluge.exe", "deluge", "deluged.exe", "deluged", "deluge-gtk", "vuze.exe", "vuze",
    "azureus.exe", "azureus", "tixati.exe", "tixati", "frostwire.exe", "frostwire", "biglybt.exe", "biglybt",
    "Transmission", "qBittorrent", "Deluge", "ktorrent", "rtorrent", "picotorrent.exe", "tribler",
];

pub const AUTO: &str = "Auto";
pub const FALLBACK: &str = "Fallback";
pub const TEST_URL: &str = "https://www.gstatic.com/generate_204";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct RuntimeOptions {
    pub mixed_port: u16,
    /// Mihomo controller port. The engine picks a free one for every run; this value is
    /// only what the generators write.
    pub controller_port: u16,
    /// Bearer secret for the Mihomo controller; regenerated per install.
    pub secret: String,
    /// Password of [`LOCAL_USER`] on the local ports only Kova itself uses (smart
    /// routing's probes, the Xray bridge) and, on Android, on the proxy port, which every
    /// app on the phone could otherwise use. Made once per install.
    pub local_password: String,
    pub allow_lan: bool,
    pub ipv6: bool,
    pub mode: Mode,
    pub log_level: LogLevel,
    pub sniff: bool,
    pub tun: TunOptions,
    pub dns: DnsOptions,
    pub presets: Vec<Preset>,
    /// User rules, evaluated before presets.
    pub custom_rules: Vec<Rule>,
    /// Active profile (or combined list) for specific server targets. Set per run.
    #[serde(skip)]
    pub rule_profile: String,
    /// Add presets and custom rules in front of an imported Clash profile's own rules.
    pub apply_rules_to_clash_profiles: bool,
    /// Port Xray exposes its metrics (traffic counters, observatory) on. Picked per run.
    pub xray_metrics_port: u16,
    pub geodata: GeoSource,
    /// Processes whose traffic always goes direct, e.g. Kova's own Xray bridge. Set per
    /// run by the engine; never stored.
    #[serde(skip)]
    pub bypass_processes: Vec<String>,
    /// Destination addresses (CIDR) kept out of the TUN routes, e.g. the servers the Xray
    /// bridge talks to. Unlike rules this also holds in Global mode. Set per run.
    #[serde(skip)]
    pub tun_exclude: Vec<String>,
    /// Learn sites that fail on their usual path and route them the other way.
    pub smart_routing: bool,
    /// Let smart routing also correct an imported Clash profile's own rules, not just
    /// traffic that only the catch-all matched. Learned sites then come before the
    /// profile's rules.
    pub smart_profile_rules: bool,
    /// Let smart routing check sites that fail through the proxy directly, and send
    /// those that work direct. Off by default: the direct check and the route after it
    /// show the user's own address to the site.
    pub smart_learn_direct: bool,
    /// Where this run's smart routing lives. Set per run when it is on.
    #[serde(skip)]
    pub smart: Option<SmartRuntime>,
    /// Switch away from a manually selected Mihomo server after two failed transfers.
    /// Changing this adds or removes listeners, so it requires a restart.
    pub switch_on_stall: bool,
    /// Loopback port for this run's transfer checks, picked by the engine.
    #[serde(skip)]
    pub stall_port: Option<u16>,
    /// Separate loopback port for checks through GLOBAL when the mode changes live.
    #[serde(skip)]
    pub stall_global_port: Option<u16>,
    /// Fresh random password for [`LOCAL_USER`] on both stall listeners, supplied by the engine.
    #[serde(skip)]
    pub stall_password: String,
    /// Android: the VPN interface's file descriptor, which the core uses as its TUN
    /// device instead of creating one. Set per run.
    #[serde(skip)]
    pub tun_fd: Option<i32>,
    /// Run without the routing data (geoip.dat, geosite.dat), which could not be had:
    /// every rule that needs it is left out and everything else goes through the proxy,
    /// through which the data is then fetched. Set per run.
    #[serde(skip)]
    pub without_geodata: bool,
    /// The profile is a local one, the user's own config, which may add certificate
    /// authorities for Mihomo to trust. Set per run.
    #[serde(skip)]
    pub own_profile: bool,
    /// This exact local profile body has been approved for Xray certificate trust.
    #[serde(skip)]
    pub approved_xray_authorities: bool,
    /// Beta. Make connections to the servers harder for DPI to recognise: the TLS
    /// handshake goes out in small pieces and UDP connections start with random packets.
    /// Done by a local Xray that every server connection is dialled through.
    pub anti_dpi: bool,
    /// Local port of that Xray, set per run when Anti-DPI is on and Xray is installed.
    #[serde(skip)]
    pub anti_dpi_port: Option<u16>,
    /// The installed Xray is older than v26.3.23, which brought Finalmask's fragment and
    /// noise: Anti-DPI then uses the Direct outbound's own `fragment` and `noises`, which
    /// newer Xray only warns about. Set per run.
    #[serde(skip)]
    pub xray_legacy_masks: bool,
    /// SHA-256 of the certificate of each server (by name) whose link turns certificate
    /// checks off, for Xray to pin: Xray no longer accepts "allowInsecure". Set per run.
    #[serde(skip)]
    pub cert_pins: std::collections::HashMap<String, String>,
    /// Where this run's Mihomo can be asked whether it carries traffic. Set per run.
    #[serde(skip)]
    pub ready_tunnel: Option<ReadyTunnel>,
    /// Address that latency tests and the automatic groups check through each server.
    /// Empty: [`TEST_URL`].
    pub test_url: String,
    /// Countries (codes such as "RU") whose servers are left out, told by their names.
    pub hidden_countries: Vec<String>,
    /// Protocols whose servers are left out, named as Kova shows them ("VLESS", "VMess",
    /// "Shadowsocks", ...; see `Node::protocol_label`).
    pub hidden_protocols: Vec<String>,
    /// Where known torrent clients' traffic goes; `None` leaves it to the other rules.
    pub torrent: Option<TorrentRoute>,
    /// How many milliseconds faster another server must be before the Fastest-server
    /// groups switch to it. 0 switches at any difference; [`NEVER_SWITCH`] never does.
    pub auto_tolerance: u32,
}

/// User name on the local ports only Kova uses; see [`RuntimeOptions::local_password`].
pub const LOCAL_USER: &str = "kova";

/// A tunnel in Mihomo's config from one port of this computer to another, which Kova
/// holds. What is sent into it arrives there once Mihomo carries traffic, in every mode
/// and whatever the profile's rules say: before that Mihomo closes what comes in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReadyTunnel {
    /// Where Mihomo listens.
    pub port: u16,
    /// Where it sends what comes in.
    pub target: u16,
}

/// Per-run parts of smart routing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SmartRuntime {
    /// Base URL Mihomo fetches the learned rule lists from, ending in `/`.
    pub lists_url: String,
    /// Local ports that skip the rules and always go direct, or always use the main
    /// group; Kova checks a site both ways through them.
    pub direct_port: u16,
    pub proxy_port: u16,
    /// Password of [`LOCAL_USER`] on the probe ports; empty for none.
    pub password: String,
    /// Which failures to act on.
    pub scope: crate::smart::Scope,
}

impl Default for RuntimeOptions {
    fn default() -> Self {
        Self {
            mixed_port: 7890,
            controller_port: 9097,
            secret: String::new(),
            local_password: String::new(),
            allow_lan: false,
            ipv6: true,
            mode: Mode::Rule,
            log_level: LogLevel::Info,
            sniff: true,
            tun: TunOptions::default(),
            dns: DnsOptions::default(),
            presets: vec![Preset::DirectRu, Preset::BlockAds],
            custom_rules: Vec::new(),
            rule_profile: String::new(),
            apply_rules_to_clash_profiles: true,
            xray_metrics_port: 9098,
            geodata: GeoSource::Default,
            bypass_processes: Vec::new(),
            tun_exclude: Vec::new(),
            smart_routing: false,
            smart_profile_rules: false,
            smart_learn_direct: false,
            smart: None,
            switch_on_stall: false,
            stall_port: None,
            stall_global_port: None,
            stall_password: String::new(),
            tun_fd: None,
            without_geodata: false,
            own_profile: false,
            approved_xray_authorities: false,
            anti_dpi: false,
            anti_dpi_port: None,
            xray_legacy_masks: false,
            cert_pins: Default::default(),
            ready_tunnel: None,
            test_url: String::new(),
            hidden_countries: Vec::new(),
            hidden_protocols: Vec::new(),
            torrent: None,
            auto_tolerance: 50,
        }
    }
}

/// The tolerance (ms) that means "never move to a faster server". It is far above any real
/// delay (alive ones are at most the 5000 ms test timeout) but low enough that delay +
/// tolerance fits Mihomo's 16-bit arithmetic; 65535 would wrap around and turn "never" into
/// "always".
pub const NEVER_SWITCH: u32 = 30000;

impl RuntimeOptions {
    /// The switch tolerance the Fastest-server groups use. [`NEVER_SWITCH`] is the cap, far
    /// above any real delay: such a group stays on its server until that one stops answering.
    /// Larger stored values (65535 from older versions) are brought down to it.
    pub fn tolerance(&self) -> u32 {
        self.auto_tolerance.min(NEVER_SWITCH)
    }

    /// The address latency is tested with.
    pub fn test_url(&self) -> &str {
        let u = self.test_url.trim();
        if u.is_empty() { TEST_URL } else { u }
    }

    /// Why the test address can't be used.
    pub fn test_url_problem(&self) -> Option<&'static str> {
        let u = self.test_url.trim();
        if u.is_empty() {
            return None;
        }
        let rest = u.strip_prefix("https://").or_else(|| u.strip_prefix("http://"));
        match rest {
            Some(r) if !r.is_empty() && !r.starts_with('/') && !u.chars().any(|c| c.is_whitespace() || c.is_control()) => None,
            _ => Some("it must be an http:// or https:// address"),
        }
    }

    /// Whether a server called `name` is in a country the user hid.
    pub fn hides(&self, name: &str) -> bool {
        !self.hidden_countries.is_empty() && country_of(name).is_some_and(|c| self.hidden_countries.iter().any(|h| h.eq_ignore_ascii_case(&c)))
    }

    /// Whether servers of the protocol Kova shows as `label` ("VLESS") are hidden.
    pub fn hides_protocol(&self, label: &str) -> bool {
        self.hidden_protocols.iter().any(|h| h.eq_ignore_ascii_case(label))
    }

    /// Whether the user hid this server, by its country or by its protocol.
    pub fn hides_node(&self, n: &crate::model::Node) -> bool {
        self.hides(&n.name) || self.hides_protocol(&n.protocol_label())
    }

    /// Custom rules, then torrent clients, then presets. LAN and the catch-all come from
    /// `tail_rules()`.
    pub fn rules(&self) -> Vec<Rule> {
        self.owned_rules().into_iter().map(|(_, r)| r).collect()
    }

    /// The user's own rules that go into a config, each with its place in `custom_rules`.
    /// One switched off is left out, as is one saved before Kova checked them, which Mihomo
    /// can't read, rather than keeping every connection from starting.
    fn used_custom_rules(&self) -> impl Iterator<Item = (usize, Rule)> + '_ {
        let plain = self.custom_rules.iter().enumerate().filter(|(_, r)| !r.disabled).map(|(i, r)| (i, r.with_plain_length()));
        plain.filter(|(_, r)| r.saved_problem().is_none() && self.can_use(r))
    }

    /// Where each of the user's own rules, in the order of `custom_rules`, stands among
    /// [`RuntimeOptions::rules`], which is also its place in the config after the programs
    /// kept direct; `None` for one this run leaves out.
    pub fn custom_rule_places(&self) -> Vec<Option<usize>> {
        let mut places = vec![None; self.custom_rules.len()];
        for (place, (i, _)) in self.used_custom_rules().enumerate() {
            places[i] = Some(place);
        }
        places
    }

    /// [`RuntimeOptions::rules`], each with whose it is.
    pub(crate) fn owned_rules(&self) -> Vec<(Owner, Rule)> {
        let mut out: Vec<(Owner, Rule)> = self.used_custom_rules().map(|(_, r)| (Owner::User, r)).collect();
        if let Some(route) = self.torrent {
            out.extend(TORRENT_CLIENTS.iter().map(|c| (Owner::Torrent, Rule::new(RuleKind::ProcessName, *c, route.target()))));
        }
        for p in Preset::ALL.into_iter().filter(|p| self.presets.contains(p)) {
            out.extend(p.rules().into_iter().map(|r| (Owner::Preset { preset: p }, r)));
        }
        out.retain(|(_, r)| self.can_use(r));
        out
    }

    /// LAN goes direct, then the catch-all: the main group, or DIRECT when only blocked
    /// sites should be proxied (which needs the routing data to tell what is blocked).
    pub fn tail_rules(&self) -> Vec<Rule> {
        let catch_all = if self.presets.contains(&Preset::ProxyBlockedRu) && !self.without_geodata { "DIRECT" } else { PROXY };
        let mut out = vec![
            Rule::new(RuleKind::Geosite, "private", "DIRECT"),
            Rule::new(RuleKind::IpCidr, "10.0.0.0/8", "DIRECT"),
            Rule::new(RuleKind::IpCidr, "172.16.0.0/12", "DIRECT"),
            Rule::new(RuleKind::IpCidr, "192.168.0.0/16", "DIRECT"),
            Rule::new(RuleKind::IpCidr, "127.0.0.0/8", "DIRECT"),
            Rule::new(RuleKind::Match, String::new(), catch_all),
        ];
        out.retain(|r| self.can_use(r));
        out
    }

    /// Whether a rule can work in this run: rules on GeoSite and GeoIP lists need the
    /// routing data.
    pub fn can_use(&self, r: &Rule) -> bool {
        !(self.without_geodata && matches!(r.kind, RuleKind::Geosite | RuleKind::Geoip))
    }

    /// Geodata categories the enabled presets need, as (geosite, geoip).
    pub fn needed_categories(&self) -> (Vec<&'static str>, Vec<&'static str>) {
        let mut site = vec!["private"];
        let mut ip = Vec::new();
        for p in &self.presets {
            let (s, i) = p.needs();
            site.extend_from_slice(s);
            ip.extend_from_slice(i);
        }
        (site, ip)
    }

    pub fn listen_addr(&self) -> &'static str {
        if self.allow_lan { "0.0.0.0" } else { "127.0.0.1" }
    }

    /// Drop presentation fields from the runtime copy of these options.
    pub fn without_rule_metadata(mut self) -> Self {
        for rule in &mut self.custom_rules {
            rule.note = None;
            rule.group = None;
        }
        self
    }

    /// These with the fields that only shape rules and groups taken from `from`: what a
    /// running Mihomo can take by loading a new config, without starting over. Everything
    /// else (ports, TUN, DNS, mode, routing data, ...) stays.
    pub fn with_routing_of(&self, from: &RuntimeOptions) -> RuntimeOptions {
        RuntimeOptions {
            presets: from.presets.clone(),
            custom_rules: from.custom_rules.clone(),
            torrent: from.torrent,
            apply_rules_to_clash_profiles: from.apply_rules_to_clash_profiles,
            smart_profile_rules: from.smart_profile_rules,
            smart_learn_direct: from.smart_learn_direct,
            test_url: from.test_url.clone(),
            auto_tolerance: from.auto_tolerance,
            ..self.clone()
        }
    }

    /// The routing data categories Kova's own rules name, as (geosite, geoip), written
    /// the way the data files list them. A core refuses a config that names one its files
    /// don't have.
    pub fn rule_categories(&self) -> (Vec<String>, Vec<String>) {
        let (mut site, mut ip) = (Vec::new(), Vec::new());
        for r in self.rules().into_iter().chain(self.tail_rules()) {
            let list = match r.kind {
                RuleKind::Geosite => &mut site,
                RuleKind::Geoip => &mut ip,
                _ => continue,
            };
            // "category-ru@ads" is the category with a filter on its entries.
            let name = r.value.split('@').next().unwrap_or_default().trim().to_ascii_lowercase();
            // Mihomo knows "lan" by itself; a negation names no category of its own.
            let builtin = r.kind == RuleKind::Geoip && name == "lan";
            if !name.is_empty() && !name.starts_with('!') && !builtin && !list.contains(&name) {
                list.push(name);
            }
        }
        (site, ip)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_geodata_ids_hash_the_ordered_pair_including_signatures() {
        let id = |ip: &str, site: &str| GeoSource::Custom { geoip: ip.into(), geosite: site.into() }.id();
        let ip = "https://example.test/ip?signature=first-secret";
        let site = "https://example.test/site?token=second-secret";
        let key = id(ip, site);
        assert!(key.starts_with("custom:sha256:"));
        assert!(!key.contains("example.test") && !key.contains("secret"));
        assert_eq!(key, id(ip, site));
        assert_ne!(key, id(site, ip));
        assert_ne!(key, id(&format!("{ip}2"), site));
        assert_ne!(key, id(ip, &format!("{site}2")));
        assert_ne!(id("a|b", "c"), id("a", "b|c"));
        assert_eq!(GeoSource::Default.id(), "default");
        assert_eq!(GeoSource::Runetfreedom.id(), "runetfreedom");
    }

    /// A rule Mihomo would refuse is caught before it stops every connection.
    #[test]
    fn rules_mihomo_cant_read_are_caught() {
        let rule = |kind, value: &str| Rule::new(kind, value, PROXY);
        for bad in [rule(RuleKind::DomainSuffix, "a.com,DIRECT"), rule(RuleKind::Domain, ""), rule(RuleKind::IpCidr, "10.0.0.0"), rule(RuleKind::IpCidr, "10.0.0.0/33"), rule(RuleKind::Domain, "a b.com")] {
            assert!(bad.problem().is_some(), "{bad:?}");
        }
        for good in [rule(RuleKind::DomainSuffix, "example.com"), rule(RuleKind::IpCidr, "2001:db8::/32"), rule(RuleKind::ProcessName, "My App.exe"), rule(RuleKind::Match, "")] {
            assert_eq!(good.problem(), None, "{good:?}");
        }
        let o = RuntimeOptions { custom_rules: vec![rule(RuleKind::IpCidr, "nonsense"), rule(RuleKind::Domain, "ok.example")], ..Default::default() };
        assert_eq!(o.rules().iter().filter(|r| r.kind == RuleKind::IpCidr).count(), 0, "an old bad rule is left out");
    }

    #[test]
    fn domain_rule_validation_keeps_literal_boundaries_and_saved_text() {
        let rule = |value: &str| Rule::new(RuleKind::DomainSuffix, value, "REJECT");
        for (typed, alternative) in [
            (" РФ ", Some(" xn--p1ai ")),
            (".РФ.", Some(".xn--p1ai.")),
            ("*.Example.COM.", None),
            ("_Local", None),
            ("router", None),
        ] {
            let rule = rule(typed);
            assert_eq!(rule.problem(), None, "{typed}");
            assert_eq!(rule.idna_alternative().as_deref(), alternative, "{typed}");
            assert_eq!(rule.value, typed);
        }
        let dotted = rule(".РФ.");
        assert_eq!(dotted.to_clash(PROXY), "OR,((DOMAIN-SUFFIX,.РФ.),(DOMAIN-SUFFIX,.xn--p1ai.)),REJECT");
        assert!(dotted.matches_mihomo_rule("OR", "((DomainSuffix,.рф.) || (DomainSuffix,.xn--p1ai.))"));
        assert!(!dotted.matches_mihomo_rule("OR", "((DomainSuffix,рф) || (DomainSuffix,xn--p1ai))"));
        assert!(!dotted.matches_mihomo_rule("DomainSuffix", ".xn--p1ai."));

        // IDNA can turn Unicode punctuation into a delimiter. An old rule with that
        // character keeps its literal so it cannot change the structure of the config.
        let old = rule("one，two.example");
        assert_eq!(old.problem(), Some("enter a valid domain name or its ASCII punycode spelling"));
        let opts = RuntimeOptions { custom_rules: vec![old.clone()], ..Default::default() };
        assert_eq!(opts.custom_rule_places(), [Some(0)]);
        assert_eq!(opts.rules()[0].to_clash(PROXY), "DOMAIN-SUFFIX,one，two.example,REJECT");
        assert_eq!(old.log_key(), "DomainSuffix(one，two.example)");
    }

    /// Mihomo refuses a whole config for a prefix length written `/032` or `/+8`: no new
    /// rule may have one, and one saved earlier goes into the config written plainly.
    #[test]
    fn prefix_lengths_are_written_as_mihomo_reads_them() {
        let rule = |value: &str| Rule::new(RuleKind::IpCidr, value, "DIRECT");
        for bad in ["10.0.0.0/08", "10.0.0.0/00", "10.0.0.0/032", "10.0.0.0/+8", "2001:db8::/032", "2001:db8::/+32"] {
            assert!(rule(bad).problem().is_some(), "{bad}");
        }
        for good in ["0.0.0.0/0", " 10.0.0.0/8 ", "10.0.0.1/32", "2001:db8::/128"] {
            assert_eq!(rule(good).problem(), None, "{good}");
        }
        let saved = vec![rule("10.0.0.0/08"), rule("2001:db8::/+32"), rule("10.0.0.0/+33")];
        let o = RuntimeOptions { custom_rules: saved, presets: Vec::new(), ..Default::default() };
        let used: Vec<String> = o.rules().into_iter().map(|r| r.value).collect();
        assert_eq!(used, ["10.0.0.0/8", "2001:db8::/32"], "one too long stays out");
        assert_eq!(o.custom_rules[0].log_key(), "IPCIDR(10.0.0.0/8)");
    }

    #[test]
    fn newly_written_mapped_ranges_need_a_prefix_that_fits_ipv4() {
        let rule = |value: &str| Rule::new(RuleKind::IpCidr, value, "REJECT");
        for valid in ["::ffff:10.0.0.0/96", "::FFFF:0A00:0/128", "::10.0.0.0/95", "::fffe:0:0/95"] {
            assert_eq!(rule(valid).problem(), None, "{valid}");
        }
        for (input, ipv4) in [
            ("::ffff:0.0.0.0/96", "0.0.0.0/0"),
            ("::ffff:10.0.0.0/104", "10.0.0.0/8"),
            ("::FFFF:C000:0207/128", "192.0.2.7/32"),
        ] {
            let mapped = rule(input);
            assert_eq!(mapped.to_clash(PROXY), format!("IP-CIDR,{ipv4},REJECT,no-resolve"));
            assert_eq!(mapped.log_key(), format!("IPCIDR({ipv4})"));
            assert_eq!(mapped.value, input);
        }
        let saved = rule("::ffff:10.0.0.0/95");
        assert!(saved.problem().is_some_and(|why| why.contains("/96 through /128")));
        assert!(rule("::ffff:10.0.0.0/129").problem().is_some());
        let opts = RuntimeOptions { custom_rules: vec![saved.clone()], ..Default::default() };
        assert_eq!(opts.custom_rule_places(), [Some(0)]);
        assert_eq!(opts.rules()[0], saved);
        assert_eq!(saved.to_clash(PROXY), "IP-CIDR,::ffff:10.0.0.0/95,REJECT,no-resolve");
        assert_eq!(saved.log_key(), "IPCIDR(::ffff:10.0.0.0/95)");
    }

    /// Torrent clients get one rule each, after the user's own rules and before presets.
    #[test]
    fn torrent_choice_makes_one_rule_per_client() {
        let own = Rule::new(RuleKind::ProcessName, "qbittorrent.exe", "DIRECT");
        let mut o = RuntimeOptions { custom_rules: vec![own.clone()], ..Default::default() };
        assert!(!o.rules().iter().any(|r| r.value == "deluge.exe"), "no choice, no rules");
        for (route, target) in [(TorrentRoute::Proxy, PROXY), (TorrentRoute::Direct, "DIRECT"), (TorrentRoute::Block, "REJECT")] {
            o.torrent = Some(route);
            let rules = o.rules();
            assert_eq!(rules[0], own, "the user's rule for the same process comes first");
            let torrent: Vec<&Rule> = rules.iter().filter(|r| r.kind == RuleKind::ProcessName).skip(1).collect();
            assert_eq!(torrent.len(), TORRENT_CLIENTS.len());
            assert!(torrent.iter().all(|r| r.target == target), "{route:?}");
            assert!(rules[1..=TORRENT_CLIENTS.len()].iter().all(|r| r.kind == RuleKind::ProcessName), "before the presets");
        }
    }

    #[test]
    fn old_settings_without_torrent_still_load() {
        let o: RuntimeOptions = serde_json::from_str(r#"{"mixed_port": 7000}"#).unwrap();
        assert_eq!((o.torrent, o.auto_tolerance), (None, 50));
        let mut o = o;
        o.torrent = Some(TorrentRoute::Block);
        o.auto_tolerance = 120;
        let json = serde_json::to_string(&o).unwrap();
        assert!(json.contains(r#""torrent":"block""#), "{json}");
        assert_eq!(serde_json::from_str::<RuntimeOptions>(&json).unwrap(), o);
        assert_eq!(serde_json::from_str::<RuntimeOptions>(r#"{"torrent": null}"#).unwrap().torrent, None);
    }

    #[test]
    fn only_the_stall_switch_is_saved() {
        let mut o: RuntimeOptions = serde_json::from_str(r#"{"stall_port":5005,"stall_global_port":5006,"stall_password":"old"}"#).unwrap();
        assert!(!o.switch_on_stall);
        assert!(o.stall_port.is_none() && o.stall_global_port.is_none() && o.stall_password.is_empty());

        o.switch_on_stall = true;
        o.stall_port = Some(5005);
        o.stall_global_port = Some(5006);
        o.stall_password = "per-run".into();
        let saved = serde_json::to_value(&o).unwrap();
        assert_eq!(saved["switch_on_stall"], true);
        for key in ["stall_port", "stall_global_port", "stall_password"] {
            assert!(saved.get(key).is_none());
        }
        let restored: RuntimeOptions = serde_json::from_value(saved).unwrap();
        assert!(restored.switch_on_stall);
        assert!(restored.stall_port.is_none() && restored.stall_global_port.is_none() && restored.stall_password.is_empty());
        assert_eq!(o.with_routing_of(&RuntimeOptions::default()), o);
    }

    #[test]
    fn only_rule_and_group_settings_count_as_routing() {
        let old = RuntimeOptions::default();
        let rule = Rule::new(RuleKind::DomainSuffix, "example.com", PROXY);
        for change in [
            RuntimeOptions { presets: Vec::new(), ..old.clone() },
            RuntimeOptions { custom_rules: vec![rule], ..old.clone() },
            RuntimeOptions { torrent: Some(TorrentRoute::Block), ..old.clone() },
            RuntimeOptions { auto_tolerance: 200, ..old.clone() },
            RuntimeOptions { test_url: "https://a.example/204".into(), ..old.clone() },
            RuntimeOptions { apply_rules_to_clash_profiles: false, ..old.clone() },
            RuntimeOptions { smart_profile_rules: true, ..old.clone() },
            RuntimeOptions { smart_learn_direct: true, ..old.clone() },
        ] {
            assert_eq!(old.with_routing_of(&change), change);
        }
        for change in [
            RuntimeOptions { mixed_port: 7001, ..old.clone() },
            RuntimeOptions { allow_lan: true, ..old.clone() },
            RuntimeOptions { ipv6: false, ..old.clone() },
            RuntimeOptions { mode: Mode::Global, ..old.clone() },
            RuntimeOptions { sniff: false, ..old.clone() },
            RuntimeOptions { tun: TunOptions { enabled: true, ..old.tun.clone() }, ..old.clone() },
            RuntimeOptions { dns: DnsOptions { fake_ip: false, ..old.dns.clone() }, ..old.clone() },
            RuntimeOptions { geodata: GeoSource::Runetfreedom, ..old.clone() },
            RuntimeOptions { smart_routing: true, ..old.clone() },
            RuntimeOptions { switch_on_stall: true, ..old.clone() },
            RuntimeOptions { anti_dpi: true, ..old.clone() },
            RuntimeOptions { hidden_countries: vec!["RU".into()], ..old.clone() },
            RuntimeOptions { hidden_protocols: vec!["VMess".into()], ..old.clone() },
            RuntimeOptions { log_level: LogLevel::Debug, ..old.clone() },
        ] {
            assert_ne!(old.with_routing_of(&change), change);
        }
    }

    #[test]
    fn rule_categories_are_the_ones_the_data_files_list() {
        let rule = |kind, value: &str| Rule::new(kind, value, "DIRECT");
        let o = RuntimeOptions {
            presets: vec![Preset::ProxyBlockedRu],
            custom_rules: vec![rule(RuleKind::Geosite, "Google@ads"), rule(RuleKind::Geoip, "LAN"), rule(RuleKind::Geoip, "US"), rule(RuleKind::Domain, "a.example")],
            ..Default::default()
        };
        let (site, ip) = o.rule_categories();
        assert_eq!(site, ["google", "ru-blocked", "private"]);
        assert_eq!(ip, ["us", "ru-blocked"]);
        // Every list a preset needs is among its rules' lists.
        for p in Preset::ALL {
            let (site, ip) = RuntimeOptions { presets: vec![p], ..Default::default() }.rule_categories();
            let (s, i) = p.needs();
            assert!(s.iter().all(|c| site.iter().any(|x| x == c)) && i.iter().all(|c| ip.iter().any(|x| x == c)), "{p:?}");
        }
    }

    /// A rule switched off stays in the settings and in a backup, and is inert: it takes no
    /// place, needs no routing data and makes no country group. Settings written before the
    /// switch existed load with every rule on.
    #[test]
    fn a_rule_switched_off_is_kept_but_inert() {
        let old: RuntimeOptions = serde_json::from_str(r#"{"custom_rules": [{"kind": "domain-suffix", "value": "a.example", "target": "DIRECT"}, {"kind": "match", "target": "Proxy"}]}"#).unwrap();
        assert!(old.custom_rules.iter().all(|r| !r.disabled));
        assert_eq!(old.custom_rule_places(), [Some(0), Some(1)]);

        let rule = |kind, value: &str, target: &str, disabled| Rule { kind, value: value.into(), target: target.into(), disabled, server: None, note: None, group: None };
        let mut o = RuntimeOptions {
            presets: Vec::new(),
            custom_rules: vec![rule(RuleKind::Geosite, "steam", "country:US", true), rule(RuleKind::Domain, "b.example", "DIRECT", false), rule(RuleKind::Geoip, "DE", "DIRECT", false)],
            ..Default::default()
        };
        let json = serde_json::to_string(&o).unwrap();
        assert_eq!(json.matches(r#""disabled":true"#).count(), 1, "{json}");
        assert_eq!(json.matches("disabled").count(), 1, "a rule that is on writes nothing: {json}");
        assert_eq!(serde_json::from_str::<RuntimeOptions>(&json).unwrap(), o);
        // The same, the way a backup and the settings file hold it.
        let saved = serde_json::to_value(&o).unwrap();
        assert_eq!(saved["custom_rules"][0]["disabled"], true);
        assert!(saved["custom_rules"][1].get("disabled").is_none());

        let used: Vec<String> = o.rules().into_iter().map(|r| r.value).collect();
        assert_eq!(used, ["b.example", "DE"]);
        assert_eq!(o.custom_rule_places(), [None, Some(0), Some(1)]);
        let (site, ip) = o.rule_categories();
        assert_eq!((site, ip), (vec!["private".to_string()], vec!["de".to_string()]), "a list that is switched off is not asked for");
        // Switched on again, the list is needed and the rule comes first.
        o.custom_rules[0].disabled = false;
        assert!(o.rule_categories().0.contains(&"steam".to_string()));
        assert_eq!(o.custom_rule_places(), [Some(0), Some(1), Some(2)]);
        // The routing a running core is given includes the switch.
        let mut off = o.clone();
        off.custom_rules[1].disabled = true;
        assert_eq!(o.with_routing_of(&off), off);
        // A rule that can't be used takes no place, and none switched off counts for another.
        o.custom_rules.insert(1, rule(RuleKind::IpCidr, "nonsense", "DIRECT", false));
        assert_eq!(o.custom_rule_places(), [Some(0), None, Some(1), Some(2)]);
        o.without_geodata = true;
        assert_eq!(o.custom_rule_places(), [None, None, Some(0), None]);
    }

    #[test]
    fn tolerance_is_kept_in_range() {
        let o = RuntimeOptions { auto_tolerance: 5000, ..Default::default() };
        assert_eq!(o.tolerance(), 5000);
        let o = RuntimeOptions { auto_tolerance: 1_000_000, ..Default::default() };
        assert_eq!(o.tolerance(), NEVER_SWITCH);
        // 65535 was stored by older versions; it wrapped in Mihomo, so it is cut down.
        let o = RuntimeOptions { auto_tolerance: 65535, ..Default::default() };
        assert_eq!(o.tolerance(), 30000);
        assert!(5000 + o.tolerance() <= u16::MAX as u32, "delay + tolerance must not wrap");
        assert_eq!(RuntimeOptions::default().tolerance(), 50);
    }
}

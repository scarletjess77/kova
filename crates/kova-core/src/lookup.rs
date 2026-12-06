//! "Where does this go?": reading what the user asks about, what Mihomo logs about the
//! connection Kova opens to find out, and whose the rule it names is. Mihomo does the
//! matching itself; nothing here decides which rule takes an address.

use std::net::{IpAddr, Ipv6Addr};

use serde::Serialize;

use crate::options::Preset;
use crate::smart::{PROVIDERS, rule_key};

/// Longer than any address or program name.
pub const MAX_INPUT: usize = 300;
/// The port asked about when none is given.
pub const DEFAULT_PORT: u16 = 443;

/// What the user asks about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Query {
    /// A host as it goes into a request: a lower-case ASCII name (other scripts in
    /// punycode) or an IP address, without brackets.
    Address { host: String, port: u16 },
    /// A program's file name, as `PROCESS-NAME` rules write it.
    Program(String),
}

impl Query {
    /// Read a domain, an IP address (either with `:port`) or a program's file name.
    /// `None` for anything else. The text comes from the window and part of it ends up in
    /// a request line, so what is let through is narrow.
    pub fn parse(input: &str) -> Option<Query> {
        if input.len() > MAX_INPUT || input.chars().any(char::is_control) {
            return None;
        }
        let text = input.trim();
        if text.is_empty() {
            return None;
        }
        if let Some(rest) = text.strip_prefix('[') {
            let (ip, after) = rest.split_once(']')?;
            let ip: Ipv6Addr = ip.parse().ok()?;
            let port = match after {
                "" => DEFAULT_PORT,
                after => parse_port(after.strip_prefix(':')?)?,
            };
            return Some(Query::Address { host: address(ip.into()), port });
        }
        if let Ok(ip) = text.parse::<IpAddr>() {
            return Some(Query::Address { host: address(ip), port: DEFAULT_PORT });
        }
        // No host has a space, and few programs but Windows' end in `.exe`.
        if text.to_ascii_lowercase().ends_with(".exe") || text.contains(char::is_whitespace) {
            return program(text);
        }
        if let Some((host, port)) = text.rsplit_once(':') {
            let port = parse_port(port)?;
            // A bare IPv6 address was read above; with a port it needs its brackets.
            if host.contains(':') {
                return None;
            }
            let host = host.parse::<IpAddr>().map(|ip| ip.to_string()).ok().or_else(|| host_name(host))?;
            return Some(Query::Address { host, port });
        }
        // A single word is a program ("firefox"); with a port it is a host of the local
        // network. A number at the end is no domain's ("python3.11"), and numbers alone
        // are a mistyped address.
        // Names in other scripts may be typed with their own full stops.
        let dotted = text.replace(['\u{3002}', '\u{ff0e}', '\u{ff61}'], ".");
        let bare = dotted.strip_suffix('.').unwrap_or(&dotted);
        let numeric = |l: &str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_digit());
        match bare.rsplit_once('.') {
            None if !bare.eq_ignore_ascii_case("localhost") => program(text),
            Some((_, last)) if numeric(last) => {
                if bare.split('.').all(numeric) { None } else { program(text) }
            }
            _ => host_name(text).map(|host| Query::Address { host, port: DEFAULT_PORT }),
        }
    }
}

/// An address as Mihomo writes it: an IPv4 one given the IPv6 way is that IPv4 one.
fn address(ip: IpAddr) -> String {
    ip.to_canonical().to_string()
}

fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok().filter(|p| *p != 0)
}

/// A domain name as browsers send it: lower case, other scripts in punycode.
fn host_name(text: &str) -> Option<String> {
    let text = text.strip_suffix('.').unwrap_or(text);
    let ascii = idna::domain_to_ascii(text).ok()?;
    // A name ending in a number reads as an IPv4 address.
    let numeric_end = ascii.rsplit('.').next().is_some_and(|l| l.bytes().all(|b| b.is_ascii_digit()));
    (crate::smart::is_dns_name(&ascii) && !numeric_end).then_some(ascii)
}

fn program(name: &str) -> Option<Query> {
    // A file name without a folder; a comma would end a rule's value.
    let bad = |c: char| "/\\:*?\"<>|,".contains(c);
    (name.len() <= 255 && !name.contains(bad) && name != "." && name != "..").then(|| Query::Program(name.to_string()))
}

/// `host:port` as a request names it, an IPv6 address in brackets.
pub fn authority(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

/// A connection Kova opened to ask about, as Mihomo's lines about it are told: by the
/// port it came from and where it asked to go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    /// The port it came from, on 127.0.0.1.
    pub source: u16,
    pub host: String,
    pub port: u16,
    /// Names the profile's `hosts` may have Mihomo write in place of the host.
    pub aliases: Vec<String>,
}

/// A line of Mihomo's log about such a connection, cut only where Kova knows what stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line<'a> {
    /// Opened or rejected: what follows the destination, such as `match Match using DIRECT`.
    Opened(&'a str),
    /// Not opened: where it was sent and by which rule, as the line gives them ahead of
    /// the connection, and why it failed.
    Failed { sent_to: &'a str, error: &'a str },
}

impl Sent {
    /// `line` as one of Mihomo's two about this connection, rejected ones included:
    /// `[TCP] 127.0.0.1:1(a.exe) --> x.com:443 match Match using Proxy[node]` or
    /// `[TCP] dial Proxy (match Match/) 127.0.0.1:1(a.exe) --> x.com:443 error: EOF`.
    /// The source and the destination must stand where Mihomo writes them: a profile
    /// names groups, servers and rules as it likes, this connection's port and address
    /// among them.
    pub fn line<'a>(&self, line: &'a str) -> Option<Line<'a>> {
        self.read(line, true)
    }

    /// [`Sent::line`] once the question is over and the port may be another connection's:
    /// a name Mihomo looked an address up for no longer counts, only the destination
    /// asked and the names the profile's `hosts` give.
    pub fn late_line<'a>(&self, line: &'a str) -> Option<Line<'a>> {
        self.read(line, false)
    }

    fn read<'a>(&self, line: &'a str, looked_up: bool) -> Option<Line<'a>> {
        let source = format!("127.0.0.1:{}", self.source);
        // After the source, the program in brackets when Mihomo knows it.
        let program = |rest: &str| rest.is_empty() || (rest.starts_with('(') && rest.ends_with(')'));
        let rest = line.strip_prefix("[TCP] ")?;
        if let Some(rest) = rest.strip_prefix("dial ") {
            // A profile's names come ahead of the connection here: the last arrow is Mihomo's.
            let (ahead, tail) = rest.rsplit_once(" --> ")?;
            let at = ahead.rfind(&format!(" {source}"))?;
            let (to, error) = tail.split_once(" error: ")?;
            (program(&ahead[at + 1 + source.len()..]) && self.goes_to(to, looked_up)).then_some(Line::Failed { sent_to: &ahead[..at], error })
        } else {
            // Here they come after the destination.
            let (ahead, tail) = rest.strip_prefix(&source)?.split_once(" --> ")?;
            let (to, said) = tail.split_once(' ')?;
            (program(ahead) && self.goes_to(to, looked_up)).then_some(Line::Opened(said))
        }
    }

    /// Whether `to`, a destination as Mihomo writes it, is this connection's.
    /// `looked_up`: also under a name Mihomo looked the address asked up for.
    fn goes_to(&self, to: &str, looked_up: bool) -> bool {
        if to == authority(&self.host, self.port) {
            return true;
        }
        let Some(name) = to.strip_suffix(&format!(":{}", self.port)) else { return false };
        // Mihomo writes a name it knows in place of what was asked: one the profile's
        // `hosts` put there, or for an address the name it looked that address up for.
        let renamed = || looked_up && self.host.parse::<IpAddr>().is_ok() && !name.is_empty() && !name.starts_with('[') && name.parse::<IpAddr>().is_err();
        self.aliases.iter().any(|a| a == name) || renamed()
    }
}

/// What a [`Line`] says of the route.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Said {
    /// The rule that chose it, as a [`rule_key`]; `None` when none did.
    pub rule: Option<String>,
    /// That rule's place among the running ones, when it is one of them.
    pub at: Option<usize>,
    /// `DIRECT`, `REJECT`, `Group[server]`, or for a failure the rule's target alone.
    pub outbound: String,
    /// Why Mihomo could not open it.
    pub error: Option<String>,
}

/// Whether `outbound`, as the log names it (`target` or `target[server]`), is `target`'s.
pub fn leads_to(outbound: &str, target: &str) -> bool {
    outbound.strip_prefix(target).is_some_and(|rest| rest.is_empty() || rest.starts_with('['))
}

impl Line<'_> {
    /// Read with the running rules, as (kind, payload, target). A rule's name is taken
    /// whole from them, so that no name of a rule or group is cut at words of its own,
    /// such as ` using `.
    pub fn said(&self, rules: &[(&str, &str, &str)]) -> Said {
        // The target tells apart two rules that read the same, the length one whose name
        // begins another's; of equals the first.
        type Found<'a> = (bool, usize, std::cmp::Reverse<usize>, String, &'a str);
        let best = |found: &mut dyn Iterator<Item = Found<'_>>| found.max_by_key(|f| (f.0, f.1, f.2)).map(|(_, _, at, rule, outbound)| (Some(rule), Some(at.0), outbound.to_string()));
        let numbered = rules.iter().enumerate();
        let (rule, at, outbound, error) = match *self {
            Line::Opened(said) => match said.strip_prefix("match ") {
                Some(matched) => {
                    let mut found = numbered.filter_map(|(at, (kind, payload, target))| {
                        let rule = rule_key(kind, payload);
                        let outbound = matched.strip_prefix(&rule)?.strip_prefix(" using ")?;
                        Some((*kind == "SubRules" || leads_to(outbound, target), rule.len(), std::cmp::Reverse(at), rule, outbound))
                    });
                    let (rule, at, outbound) = best(&mut found).unwrap_or_else(|| match matched.split_once(" using ") {
                        Some((rule, outbound)) => (Some(rule.to_string()), None, outbound.to_string()),
                        None => (None, None, matched.to_string()),
                    });
                    (rule, at, outbound, None)
                }
                // `using GLOBAL`, `doesn't match any rule using DIRECT`.
                None => (None, None, said.rsplit_once("using ").map_or(said, |(_, outbound)| outbound).to_string(), None),
            },
            Line::Failed { sent_to, error } => {
                // `target (match Kind/value)`, or the target alone when no rule chose.
                let mut found = numbered.filter_map(|(at, (kind, payload, target))| {
                    let end = format!(" (match {kind}/{payload})");
                    let outbound = sent_to.strip_suffix(&end)?;
                    Some((*kind == "SubRules" || outbound == *target, end.len(), std::cmp::Reverse(at), rule_key(kind, payload), outbound))
                });
                let (rule, at, outbound) = best(&mut found).unwrap_or_else(|| match sent_to.rsplit_once(" (match ").and_then(|(outbound, rule)| Some((outbound, rule.strip_suffix(')')?))) {
                    Some((outbound, rule)) => {
                        let (kind, payload) = rule.split_once('/').unwrap_or((rule, ""));
                        (Some(rule_key(kind, payload)), None, outbound.to_string())
                    }
                    None => (None, None, sent_to.to_string()),
                });
                (rule, at, outbound, Some(error.to_string()))
            }
        };
        Said { rule, at, outbound, error }
    }
}

/// Whose a rule of the running config is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "from", rename_all = "kebab-case")]
pub enum Owner {
    /// One of the user's own rules.
    User,
    /// The user's choice for torrent clients.
    Torrent,
    /// A routing preset.
    Preset { preset: Preset },
    /// Smart routing's learned lists.
    Learned,
    /// A rule Kova adds by itself: its helper programs, the local network, and for a
    /// profile of servers everything else.
    Builtin,
    /// The imported profile's own rules.
    Profile,
}

/// Whose each rule of a generated config is, by its place (see
/// [`crate::gen_mihomo::rule_owners`]). A rule's name alone does not tell: a profile may
/// have the same rule as the user or Kova.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Owners {
    /// The rules Kova puts first, in order.
    pub head: Vec<Owner>,
    /// Those it puts last, in order.
    pub tail: Vec<Owner>,
    /// The learned lists are in the config.
    pub learned: bool,
    /// "Only blocked sites through the proxy" turned the profile's catch-all direct.
    pub catch_all_direct: bool,
}

impl Owners {
    /// Whose rule number `at` of `count` is, which reads `kind`, `payload`, `target` as
    /// the controller lists it.
    pub fn of(&self, at: usize, count: usize, kind: &str, payload: &str, target: &str) -> Owner {
        if let Some(owner) = self.head.get(at) {
            *owner
        } else if self.learned && kind == "RuleSet" && PROVIDERS.contains(&payload) {
            Owner::Learned
        } else if at + self.tail.len() >= count {
            self.tail[at + self.tail.len() - count]
        } else if self.catch_all_direct && kind == "Match" && target == "DIRECT" {
            Owner::Preset { preset: Preset::ProxyBlockedRu }
        } else {
            Owner::Profile
        }
    }
}

/// Whether a rule, as the controller lists it, names the program `name`: `Some(true)` for
/// a rule with further conditions, `Some(false)` for one on the program alone. Rule lists
/// and name patterns are not looked into. Mihomo compares names without regard to case.
pub fn names_program(kind: &str, payload: &str, name: &str) -> Option<bool> {
    let name = name.to_lowercase();
    let payload = payload.to_lowercase();
    let file = |path: &str| path.rsplit(['/', '\\']).next() == Some(name.as_str());
    match kind {
        "ProcessName" => (payload == name).then_some(false),
        "ProcessPath" => file(&payload).then_some(false),
        // `((ProcessName,a.exe) && (Network,udp))`
        "AND" | "OR" | "NOT" | "SubRules" => {
            let by_name = payload.contains(&format!("(processname,{name})"));
            let by_path = payload.contains("(processpath,") && (payload.contains(&format!("/{name})")) || payload.contains(&format!("\\{name})")));
            (by_name || by_path).then_some(true)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn address(host: &str, port: u16) -> Option<Query> {
        Some(Query::Address { host: host.into(), port })
    }

    #[test]
    fn reads_domains_and_addresses_with_or_without_a_port() {
        for (input, host, port) in [
            ("example.org", "example.org", 443),
            ("  Sub.Example.ORG. ", "sub.example.org", 443),
            ("example.org:80", "example.org", 80),
            ("localhost", "localhost", 443),
            ("router:8080", "router", 8080),
            ("my_host.lan", "my_host.lan", 443),
            ("кто.рф", "xn--j1ail.xn--p1ai", 443),
            ("пример.example:8443", "xn--e1afmkfd.example", 8443),
            ("203.0.113.7", "203.0.113.7", 443),
            ("203.0.113.7:65535", "203.0.113.7", 65535),
            ("2001:DB8::1", "2001:db8::1", 443),
            ("::1", "::1", 443),
            ("[2001:db8::1]", "2001:db8::1", 443),
            ("[::1]:53", "::1", 53),
            ("::ffff:203.0.113.7", "203.0.113.7", 443),
            ("[::FFFF:7f00:1]:80", "127.0.0.1", 80),
        ] {
            assert_eq!(Query::parse(input), address(host, port), "{input:?}");
        }
        assert_eq!(authority("::1", 53), "[::1]:53");
        assert_eq!(authority("example.org", 80), "example.org:80");
    }

    #[test]
    fn reads_program_names() {
        for name in ["steam.exe", "Steam.EXE", "qbittorrent", "transmission-qt", "Google Chrome", "Code Helper (Renderer)", "python3.11", "g++", "Игра.exe"] {
            assert_eq!(Query::parse(name), Some(Query::Program(name.into())), "{name:?}");
        }
    }

    #[test]
    fn refuses_what_could_break_out_of_a_request() {
        let long = format!("{}.com", "a".repeat(64));
        let longer = vec!["abcdefgh"; 32].join(".");
        let program = format!("{}.exe", "a".repeat(300));
        for bad in [
            "", "   ", "example.org\r\nHost: evil", "example.org\n", "a\tb.com", "a\0.com", "evil\u{85}.com", "https://example.org", "example.org/path", "user@example.org", "a.com?x", "a%0d%0a.com", "a,b.com", "a..com", ".com", "example.org:", "example.org:0",
            "example.org:65536", "example.org:+80", "example.org:80:90", ":443", "[::1]x", "[::1", "[example.org]:80", "fe80::1%eth0", "[fe80::1%eth0]:80", "999.999.999.999", "127.1", "1.2.3.4.5", "C:\\Windows\\a.exe", "/usr/bin/curl", "..\\a.exe", "a|b.exe", "..", &long, &longer, &program,
        ] {
            assert_eq!(Query::parse(bad), None, "{bad:?}");
        }
        // Whatever is accepted as a host holds only what a name or an address may.
        for odd in ["ex\u{ad}ample.org", "ｅxample．org", "example\u{3002}org"] {
            assert_eq!(Query::parse(odd), address("example.org", 443), "{odd:?}");
        }
    }

    fn sent(source: u16, host: &str, port: u16) -> Sent {
        Sent { source, host: host.into(), port, aliases: Vec::new() }
    }

    #[test]
    fn reads_what_mihomo_logs_about_a_connection() {
        let rules = [("Domain", "other.example", "DIRECT"), ("Match", "", "Proxy"), ("GeoSite", "category-games", "DIRECT"), ("AND", "((DomainKeyword,x) && (Network,tcp))", "My (best) group")];
        let read = |c: Sent, line: &str| c.line(line).unwrap_or_else(|| panic!("not read: {line}")).said(&rules);
        let r = read(sent(62890, "modrinth.com", 443), "[TCP] 127.0.0.1:62890(Code Helper (Renderer).exe) --> modrinth.com:443 match GeoSite(category-games) using DIRECT");
        assert_eq!(r, Said { rule: Some("GeoSite(category-games)".into()), at: Some(2), outbound: "DIRECT".into(), error: None });
        let r = read(sent(5000, "::1", 80), "[TCP] 127.0.0.1:5000 --> [::1]:80 match Match using Proxy[🇵🇱 node pl]");
        assert_eq!((r.rule.as_deref(), r.at, r.outbound.as_str()), (Some("Match"), Some(1), "Proxy[🇵🇱 node pl]"));
        let r = read(sent(7, "x.com", 443), "[TCP] dial My (best) group (match AND/((DomainKeyword,x) && (Network,tcp))) 127.0.0.1:7(a b.exe) --> x.com:443 error: dial tcp 1.2.3.4:443: i/o timeout");
        assert_eq!((r.rule.as_deref(), r.at, r.outbound.as_str()), (Some("AND(((DomainKeyword,x) && (Network,tcp)))"), Some(3), "My (best) group"));
        assert_eq!(r.error.as_deref(), Some("dial tcp 1.2.3.4:443: i/o timeout"));
        // A rule the running ones don't list, as after a change, is read all the same.
        let r = read(sent(7, "x.com", 443), "[TCP] dial DIRECT (match RuleSet/gone) 127.0.0.1:7 --> x.com:443 error: EOF");
        assert_eq!((r.rule.as_deref(), r.at, r.outbound.as_str()), (Some("RuleSet(gone)"), None, "DIRECT"));
        let r = read(sent(7, "x.com", 443), "[TCP] 127.0.0.1:7 --> x.com:443 match RuleSet(gone) using REJECT");
        assert_eq!((r.rule.as_deref(), r.at, r.outbound.as_str()), (Some("RuleSet(gone)"), None, "REJECT"));
        // No rule chose the route.
        let r = read(sent(7, "x.com", 443), "[TCP] 127.0.0.1:7 --> x.com:443 doesn't match any rule using DIRECT");
        assert_eq!((r.rule, r.outbound.as_str()), (None, "DIRECT"));
        assert_eq!(read(sent(7, "x.com", 443), "[TCP] 127.0.0.1:7 --> x.com:443 using GLOBAL").rule, None);
    }

    #[test]
    fn only_lines_from_the_port_and_to_the_destination_asked_are_the_connections() {
        let ours = sent(5000, "example.org", 443);
        for other in [
            // Another port, one that begins alike, another device, another destination.
            "[TCP] 127.0.0.1:5001 --> example.org:443 match Match using DIRECT",
            "[TCP] 127.0.0.1:50000(a.exe) --> example.org:443 match Match using DIRECT",
            "[TCP] 198.18.0.1:5000(a.exe) --> example.org:443 match Match using DIRECT",
            "[TCP] 127.0.0.1:5000(a.exe) --> other.example:443 match Match using DIRECT",
            "[TCP] 127.0.0.1:5000(a.exe) --> example.org:80 match Match using DIRECT",
            "[TCP] 127.0.0.1:5000(a.exe) --> sub.example.org:443 match Match using DIRECT",
            "[TCP] dial DIRECT (match Match/) 10.0.0.2:5000 --> example.org:443 error: EOF",
            "[TCP] dial DIRECT (match Match/) 127.0.0.1:5000 --> other.example:443 error: EOF",
            // Names a profile chose, with the connection's own words in them.
            "[TCP] 198.18.0.1:9 --> x.example:443 match Match using 127.0.0.1:5000 --> example.org:443 match Match using DIRECT",
            "[TCP] dial 127.0.0.1:5000 --> example.org:443 error: a (match Match/) 198.18.0.1:9 --> x.example:443 error: EOF",
            "[TCP] dial a 127.0.0.1:5000 (match Match/) 127.0.0.1:9 --> x.example:443 error: EOF",
            "[UDP] 127.0.0.1:5000 --> example.org:443 match Match using DIRECT",
            "Start initial configuration in progress",
        ] {
            assert_eq!(ours.line(other), None, "{other}");
        }
        // They don't hide the connection's own line either, nor cut what it says.
        let rules = [("Match", "", "a --> b 127.0.0.1:9 using c")];
        let r = ours.line("[TCP] 127.0.0.1:5000(kova.exe) --> example.org:443 match Match using a --> b 127.0.0.1:9 using c[d]").unwrap().said(&rules);
        assert_eq!((r.rule.as_deref(), r.outbound.as_str()), (Some("Match"), "a --> b 127.0.0.1:9 using c[d]"));
        let r = ours.line("[TCP] dial a --> b 127.0.0.1:9 using c (match Match/) 127.0.0.1:5000(kova.exe) --> example.org:443 error: EOF").unwrap().said(&rules);
        assert_eq!((r.rule.as_deref(), r.outbound.as_str(), r.error.as_deref()), (Some("Match"), "a --> b 127.0.0.1:9 using c", Some("EOF")));
        // Mihomo may write a name in place of an address it looked up, or the one the
        // profile's `hosts` give a name.
        let bare = sent(5000, "203.0.113.7", 443);
        assert!(bare.line("[TCP] 127.0.0.1:5000 --> looked.up.example:443 match Match using DIRECT").is_some());
        assert!(bare.line("[TCP] 127.0.0.1:5000 --> 203.0.113.8:443 match Match using DIRECT").is_none());
        assert!(bare.line("[TCP] 127.0.0.1:5000 --> looked.up.example:80 match Match using DIRECT").is_none());
        // Once the question is over, only the address asked.
        assert!(bare.late_line("[TCP] 127.0.0.1:5000 --> looked.up.example:443 match Match using DIRECT").is_none());
        assert!(bare.late_line("[TCP] 127.0.0.1:5000 --> 203.0.113.7:443 match Match using DIRECT").is_some());
        let named = Sent { aliases: vec!["real.example".into()], ..sent(5000, "example.org", 443) };
        assert!(named.line("[TCP] 127.0.0.1:5000 --> real.example:443 match Match using DIRECT").is_some());
        assert!(named.line("[TCP] 127.0.0.1:5000 --> other.example:443 match Match using DIRECT").is_none());
        assert!(named.late_line("[TCP] 127.0.0.1:5000 --> real.example:443 match Match using DIRECT").is_some());
    }

    #[test]
    fn finds_the_rules_that_name_a_program() {
        assert_eq!(names_program("ProcessName", "Steam.exe", "steam.EXE"), Some(false));
        assert_eq!(names_program("ProcessName", "steam.exe", "steam"), None);
        assert_eq!(names_program("ProcessPath", r"C:\Games\Steam\steam.exe", "steam.exe"), Some(false));
        assert_eq!(names_program("ProcessPath", "/usr/bin/curl", "curl"), Some(false));
        assert_eq!(names_program("ProcessPath", "/usr/bin/libcurl", "curl"), None);
        assert_eq!(names_program("AND", "((ProcessName,steam.exe) && (Network,udp))", "steam.exe"), Some(true));
        assert_eq!(names_program("OR", r"((ProcessPath,C:\a (x86)\steam.exe) || (Network,udp))", "other.exe"), None);
        assert_eq!(names_program("NOT", "(!(ProcessPath,/opt/steam))", "steam"), Some(true));
        assert_eq!(names_program("AND", "((Domain,steam.exe) && (Network,udp))", "steam.exe"), None);
        assert_eq!(names_program("DomainSuffix", "steam.exe", "steam.exe"), None);
    }
}

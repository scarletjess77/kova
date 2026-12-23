//! Turning a downloaded subscription body (or pasted text) into nodes.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::model::{Node, dedupe_names};
use crate::{clash, links, singbox, xray_json};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Format {
    /// A full Clash / Mihomo config. Kept verbatim so its groups and rules survive.
    Clash,
    SingBox,
    /// An Xray config, or a list of them (one per server, as panels send it).
    Xray,
    /// Plain or base64 list of share links.
    Links,
    /// A WireGuard `.conf` file, such as a Cloudflare WARP profile.
    #[serde(rename = "wireguard")]
    WireGuard,
}

impl Format {
    pub fn label(self) -> &'static str {
        match self {
            Format::Clash => "Clash / Mihomo YAML",
            Format::SingBox => "sing-box JSON",
            Format::Xray => "Xray JSON",
            Format::Links => "Share links",
            Format::WireGuard => "WireGuard config",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Parsed {
    pub format: Format,
    pub nodes: Vec<Node>,
    /// Skipped entries and limitations of imported settings.
    pub warnings: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ParseError {
    #[error("the content has no proxies we can read")]
    Empty,
    /// A single invalid share link whose parser reports a reason safe to display.
    /// Both the scheme label and the reason exclude user input and credentials.
    #[error("invalid {scheme} link: {reason}")]
    ShareLink { scheme: &'static str, reason: String },
    #[error("invalid Clash config: {0}")]
    Clash(String),
    #[error("Kova cannot apply all certificates in this Xray import. Remove certificates from unsupported or unused TLS settings and try again")]
    XrayAuthorities,
}

/// Detect the format of `body` and extract its nodes.
pub fn parse(body: &str) -> Result<Parsed, ParseError> {
    let body = body.trim_start_matches('\u{feff}').trim();
    if body.is_empty() {
        return Err(ParseError::Empty);
    }

    if (body.starts_with('{') || body.starts_with('['))
        && let Ok(doc) = serde_json::from_str::<Value>(body) {
            if xray_json::looks_like(&doc) {
                let (mut nodes, warnings) = xray_json::parse(&doc);
                return finish(Format::Xray, &mut nodes, warnings);
            }
            if doc.get("outbounds").is_some() {
                let (mut nodes, warnings) = singbox::parse_outbounds(&doc);
                return finish(Format::SingBox, &mut nodes, warnings);
            }
        }

    if let Some((node, warnings)) = wireguard_conf(body) {
        return finish(Format::WireGuard, &mut vec![node], warnings);
    }
    if looks_like_clash(body) {
        let doc = clash::profile(body).map_err(ParseError::Clash)?;
        let mut nodes = Vec::new();
        let mut warnings = Vec::new();
        for p in doc.get("proxies").and_then(Value::as_array).into_iter().flatten() {
            match clash::from_clash(p) {
                Ok(n) => nodes.push(n),
                Err(e) => warnings.push(e),
            }
        }
        // A Clash config may rely entirely on proxy-providers; that is still valid.
        if nodes.is_empty() && doc.get("proxy-providers").is_none() {
            return Err(ParseError::Empty);
        }
        return Ok(Parsed { format: Format::Clash, nodes, warnings });
    }

    let decoded = decoded_links(body);
    let text = decoded.as_deref().unwrap_or(body);
    let mut nodes = Vec::new();
    let mut warnings = Vec::new();
    // Profiles and reports display at most 20 warnings, including the summary.
    const MAX_LINE_WARNINGS: usize = 20;
    let mut omitted = 0usize;
    let mut has_import_warning = false;
    let mut budget = links::Budget::default();
    let mut lines = text.lines().map(str::trim).enumerate().filter(|(_, l)| !l.is_empty() && !l.starts_with('#')).peekable();
    while let Some((index, line)) = lines.next() {
        let first = nodes.is_empty() && warnings.is_empty();
        let mut warn = |message: &dyn std::fmt::Display| {
            if warnings.len() < MAX_LINE_WARNINGS {
                warnings.push(format!("Line {}: {message}", index + 1));
            } else {
                omitted += 1;
            }
        };
        match links::parse_line(line, &mut budget) {
            Ok((entries, warning)) => {
                nodes.extend(entries);
                if let Some(message) = warning {
                    has_import_warning = true;
                    warn(&message);
                }
            }
            Err(links::LinkError::Invalid { scheme, reason })
                if matches!(scheme, "MASQUE" | "Mieru" | "Sudoku" | "TrustTunnel" | "Hysteria2" | "WireGuard") && first && lines.peek().is_none() =>
            {
                return Err(ParseError::ShareLink { scheme, reason });
            }
            // Even the first few characters or a malformed scheme can contain credentials.
            Err(links::LinkError::Scheme(_)) => warn(&"unsupported link type"),
            Err(e) => warn(&e),
        }
    }
    if omitted != 0 {
        warnings.pop();
        let what = if has_import_warning { "warnings" } else { "skipped lines" };
        warnings.push(format!("+{} more {what}", omitted + 1));
    }
    finish(Format::Links, &mut nodes, warnings)
}

/// The count and stripped body for an incoming config that supplies authorities.
pub fn without_certificate_authorities(body: &str, parsed: &Parsed) -> Result<Option<(usize, String)>, ParseError> {
    if parsed.format == Format::Clash {
        return crate::gen_mihomo::without_certificate_authorities(body.trim().trim_start_matches('\u{feff}').trim()).map_err(|e| ParseError::Clash(e.to_string()));
    }
    let Some((count, stripped)) = without_xray_certificate_authorities(body, parsed.format) else { return Ok(None) };
    // Review only a set that can be carried into Kova's generated Xray outbounds.
    let outgoing: usize = parsed.nodes.iter()
        .filter(|node| crate::compat::supports(crate::CoreKind::Xray, node))
        .filter_map(crate::gen_xray::outbound)
        .map(|outbound| xray_json::outgoing_certificate_authorities(&outbound))
        .sum();
    if outgoing != count {
        return Err(ParseError::XrayAuthorities);
    }
    Ok(Some((count, stripped)))
}

/// Remove Xray authorities from the stored body of a remote subscription.
pub fn without_xray_certificate_authorities(body: &str, format: Format) -> Option<(usize, String)> {
    let body = body.trim_start_matches('\u{feff}').trim();
    match format {
        Format::Xray => xray_json::without_certificate_authorities(body),
        Format::Links => {
            let decoded = decoded_links(body);
            let text = decoded.as_deref().unwrap_or(body);
            let mut count = 0;
            let mut stripped = String::new();
            for line in text.split_inclusive('\n') {
                if !line.trim_start().starts_with('#')
                    && let Some((removed, new_line)) = links::without_certificate_authorities(line)
                {
                    count += removed;
                    stripped.push_str(&new_line);
                } else {
                    stripped.push_str(line);
                }
            }
            if count == 0 {
                return None;
            }
            if decoded.is_some() {
                use base64::Engine as _;
                stripped = base64::engine::general_purpose::STANDARD.encode(stripped);
            }
            Some((count, stripped))
        }
        _ => None,
    }
}

/// Remove private TrustTunnel refresh URLs only from the copy sent to the share dialog.
pub fn links_for_share(body: String) -> String {
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    let padding = |c: char| c.is_whitespace() || c == '\u{feff}';
    let decoded = decoded_links(body.trim_start_matches(padding).trim_end());
    let text = decoded.as_deref().unwrap_or(&body);
    let mut shared = String::with_capacity(text.len());
    'lines: for line in text.split_inclusive('\n') {
        // Sharing uses the original body, including annotations and skipped lines.
        // Match a separate scheme, not the tail of a label such as mqtt://broker.
        let start = shared.len();
        let mut rest = line;
        while let Some(index) = rest.as_bytes().windows(5).enumerate().find_map(|(i, bytes)| {
            (bytes.eq_ignore_ascii_case(b"tt://") && (i == 0 || !rest.as_bytes()[i - 1].is_ascii_alphanumeric())).then_some(i)
        }) {
            let payload = &rest[index + 5..];
            let end = payload.find(char::is_whitespace).unwrap_or(payload.len());
            // Drop the whole line on malformed or ambiguous data, even after
            // successfully sanitizing an earlier link on the same line.
            let Some(clean) = payload[..end].strip_prefix('?').and_then(crate::trusttunnel::for_share) else {
                shared.truncate(start);
                continue 'lines;
            };
            shared.push_str(&rest[..index + 5]);
            shared.push('?');
            shared.push_str(&clean);
            rest = &payload[end..];
        }
        shared.push_str(rest);
    }
    if shared == text {
        body
    } else if decoded.is_some() {
        STANDARD.encode(shared)
    } else {
        shared
    }
}

fn decoded_links(body: &str) -> Option<String> {
    if body.contains("://") {
        return None;
    }
    links::b64_decode(body).and_then(|b| String::from_utf8(b).ok())
}

fn finish(format: Format, nodes: &mut Vec<Node>, warnings: Vec<String>) -> Result<Parsed, ParseError> {
    if nodes.is_empty() {
        return Err(ParseError::Empty);
    }
    dedupe_names(nodes);
    Ok(Parsed { format, nodes: std::mem::take(nodes), warnings })
}

/// A WireGuard `.conf`: `[Interface]` with the key and addresses, `[Peer]` with the
/// server (the first one). `None` when `body` isn't one.
fn wireguard_conf(body: &str) -> Option<(Node, Vec<String>)> {
    if !body.lines().any(|l| l.trim().eq_ignore_ascii_case("[interface]")) {
        return None;
    }
    let (mut section, mut peers) = (String::new(), 0);
    let mut get: std::collections::HashMap<(String, String), String> = Default::default();
    let mut warnings = Vec::new();
    for line in body.lines().map(|l| l.split('#').next().unwrap_or_default().trim()).filter(|l| !l.is_empty()) {
        if line.starts_with('[') {
            section = line.trim_matches(['[', ']']).trim().to_ascii_lowercase();
            if section == "peer" {
                peers += 1;
            }
            continue;
        }
        if section == "peer" && peers > 1 {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let key = (section.clone(), k.trim().to_ascii_lowercase());
            if section == "interface" && key.1 == "address" {
                let addresses = get.entry(key).or_default();
                if !addresses.is_empty() {
                    addresses.push(',');
                }
                addresses.push_str(v.trim());
            } else {
                get.insert(key, v.trim().to_string());
            }
        }
    }
    let field = |sec: &str, k: &str| get.get(&(sec.to_string(), k.to_string())).cloned().filter(|v| !v.is_empty());
    let endpoint = field("peer", "endpoint")?;
    let (host, port) = endpoint.rsplit_once(':')?;
    if peers > 1 {
        warnings.push("Only the first [Peer] of the WireGuard config is used".to_string());
    }
    // AmneziaWG's extra settings, which plain WireGuard servers don't take.
    if ["jc", "jmin", "jmax", "s1", "s2", "h1", "h2", "h3", "h4"].iter().any(|k| field("interface", k).is_some()) {
        warnings.push("The AmneziaWG settings (Jc, S1, H1, ...) aren't used".to_string());
    }
    let reserved = field("peer", "reserved")
        .map(|r| r.trim_matches(['[', ']']).split(',').filter_map(|x| x.trim().parse::<u8>().ok()).collect::<Vec<u8>>())
        .filter(|r| r.len() == 3)
        .unwrap_or_default();
    let addresses: Vec<String> = field("interface", "address").map(|a| a.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect()).unwrap_or_default();
    if addresses.is_empty() {
        return None;
    }
    let host = host.trim_matches(['[', ']']).to_string();
    let node = Node {
        name: if host.contains("cloudflareclient.com") || host.starts_with("162.159.") { "Cloudflare WARP".into() } else { format!("WireGuard {host}") },
        server: host,
        port: port.parse().ok()?,
        protocol: crate::model::Protocol::Wireguard {
            private_key: field("interface", "privatekey")?,
            public_key: field("peer", "publickey")?,
            pre_shared_key: field("peer", "presharedkey"),
            addresses: addresses.into_iter().map(|a| if a.contains('/') { a } else if a.contains(':') { format!("{a}/128") } else { format!("{a}/32") }).collect(),
            mtu: field("interface", "mtu").and_then(|m| m.parse().ok()),
            reserved,
        },
        transport: crate::model::Transport::Tcp,
        tls: None,
        udp: true,
        mux: None,
    };
    Some((node, warnings))
}

fn looks_like_clash(body: &str) -> bool {
    body.lines().any(|l| l.starts_with("proxies:") || l.starts_with("proxy-providers:") || l.starts_with("proxy-groups:"))
}

/// The `subscription-userinfo` response header: `upload=1; download=2; total=3; expire=4`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct UserInfo {
    pub upload: u64,
    pub download: u64,
    pub total: u64,
    /// Unix seconds; `None` when the plan does not expire.
    pub expire: Option<i64>,
}

/// 9999-12-31 23:59:59 UTC, the last date a page can show.
const MAX_EXPIRE: u64 = 253_402_300_799;

pub fn parse_userinfo(header: &str) -> UserInfo {
    let mut u = UserInfo::default();
    for part in header.split(';') {
        let Some((k, v)) = part.split_once('=') else { continue };
        let v = v.trim();
        // Some panels send floats such as `total=1.073741824E10`.
        let n = v.parse::<u64>().ok().or_else(|| v.parse::<f64>().ok().map(|f| f as u64));
        match k.trim() {
            "upload" => u.upload = n.unwrap_or(0),
            "download" => u.download = n.unwrap_or(0),
            "total" => u.total = n.unwrap_or(0),
            // 0 and anything past the year 9999 mean "no expiry known": no date can show it.
            "expire" => u.expire = n.filter(|e| (1..=MAX_EXPIRE).contains(e)).map(|e| e as i64),
            _ => {}
        }
    }
    u
}

/// `profile-title` may be plain text or `base64:...`.
pub fn decode_title(header: &str) -> String {
    match header.strip_prefix("base64:") {
        Some(b) => links::b64_decode(b).and_then(|v| String::from_utf8(v).ok()).unwrap_or_else(|| header.to_string()),
        None => header.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;

    #[test]
    fn sharing_strips_every_trusttunnel_subscription_and_keeps_other_fields() {
        use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

        let endpoint = b"\x01\x0bvpn.example\x02\x0d192.0.2.1:443\x05\x01u\x06\x01p";
        let name = b"\x0c\x04Home";
        let url = b"https://user:key@sub.example/private";
        let mut bytes = endpoint.to_vec();
        // Nonminimal two- and eight-byte tags and four-byte lengths are legal.
        for tag in [&[14][..], &[0x40, 14], &[0xc0, 0, 0, 0, 0, 0, 0, 14]] {
            bytes.extend_from_slice(tag);
            bytes.extend_from_slice(&[0x80, 0, 0, url.len() as u8]);
            bytes.extend_from_slice(url);
        }
        bytes.extend_from_slice(name);
        let prefix = "\u{feff}  Tt://?";
        let other = "trojan://pw@other.example:443#mqtt://broker\r\n";
        assert_eq!(links_for_share(other.into()), other);
        let suffix = format!("  \r\n# keep\r\n{other}");
        let input = format!("{prefix}{}{suffix}", URL_SAFE_NO_PAD.encode(bytes));
        let clean = format!("{prefix}{}{suffix}", URL_SAFE_NO_PAD.encode([&endpoint[..], name].concat()));
        assert_eq!(links_for_share(input.clone()), clean);
        assert_eq!(links_for_share(clean.clone()), clean);
        let wrapped = format!("\u{feff}{}\r\n", STANDARD.encode(input.trim_start_matches('\u{feff}')));
        let shared = links_for_share(wrapped);
        assert_eq!(decoded_links(&shared).unwrap(), clean.trim_start_matches('\u{feff}'));
        let parsed = parse(&shared).unwrap();
        assert_eq!(parsed.nodes.len(), 2);
        assert!(parsed.warnings.is_empty());
    }

    #[test]
    fn sharing_sanitizes_annotated_and_multiple_trusttunnel_links() {
        use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

        let endpoint = b"\x01\x0bvpn.example\x02\x0d192.0.2.1:443\x05\x01u\x06\x01p";
        let url = b"https://sub.example/private";
        let mut bytes = endpoint.to_vec();
        bytes.extend([14, url.len() as u8]);
        bytes.extend_from_slice(url);
        let dirty = URL_SAFE_NO_PAD.encode(bytes);
        let clean = URL_SAFE_NO_PAD.encode(endpoint);
        let other = "trojan://pw@other.example:443#mqtt://broker";
        let list = |value: &str| format!(
            "Saved Tt://?{value}\r\n{other}\tTT://?{value} tt://?{value}\r\n# note:tt://?{value}\n{other}\n"
        );
        let input = list(&dirty);
        let expected = list(&clean);
        assert_eq!(links_for_share(input.clone()), expected);
        assert_eq!(links_for_share(STANDARD.encode(input)), STANDARD.encode(&expected));
        assert_eq!(links_for_share(format!("tt://?{dirty} TT://?bad!\n{other}")), other);
        assert_eq!(links_for_share(format!("{other}\n[tt://?{dirty}]")), format!("{other}\n"));
    }

    #[test]
    fn sharing_drops_unparsed_trusttunnel_payloads_even_in_comments() {
        use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};

        let other = "trojan://pw@other.example:443#Other\r\n";
        let truncated = URL_SAFE_NO_PAD.encode(b"\x0e\x3fhttps://private.example");
        let body = format!("# saved TT://?{truncated}\r\n{other}tt://?{truncated}\nTt://bad\ntT://?%%");
        assert_eq!(links_for_share(body.clone()), other);
        assert_eq!(links_for_share(STANDARD.encode(body)), STANDARD.encode(other));
        assert_eq!(links_for_share("tt://?bad!".into()), "");
        let untouched = format!("  {}\r\n", STANDARD.encode(other));
        assert_eq!(links_for_share(untouched.clone()), untouched);
    }

    #[test]
    fn base64_link_list_with_bad_line() {
        let raw = "vless://id@a.example:443?security=tls#One\ntrojan://pw@b.example:443#One\nnonsense\n";
        let body = base64::engine::general_purpose::STANDARD.encode(raw);
        let p = parse(&body).unwrap();
        assert_eq!(p.format, Format::Links);
        assert_eq!(p.nodes.len(), 2);
        assert_eq!(p.nodes[1].name, "One 2");
        assert_eq!(p.warnings.len(), 1);
    }

    #[test]
    fn bad_ports_are_private_and_repeated_warnings_are_bounded() {
        let bad = "socks5://user:secret";
        assert_eq!(links::parse_link(bad).unwrap_err().to_string(), "invalid SOCKS link: bad port");
        let body = format!("{bad}\n{}trojan://pw@h:443#ok", "mieru://secret\n".repeat(1000));
        let parsed = parse(&body).unwrap();
        assert_eq!(parsed.nodes.len(), 1);
        assert_eq!(parsed.warnings.len(), 20);
        assert_eq!(parsed.warnings[0], "Line 1: invalid SOCKS link: bad port");
        assert!(parsed.warnings[18].starts_with("Line 19: invalid Mieru link: "));
        assert_eq!(parsed.warnings[19], "+982 more skipped lines");
        assert!(parsed.warnings.iter().all(|w| !w.contains("secret") && !w.contains("user")));
    }

    #[test]
    fn warning_summary_only_replaces_the_twentieth_when_there_are_more() {
        let warnings = |count| {
            let body = format!("{}trojan://pw@h:443#ok", "bad\n".repeat(count));
            parse(&base64::engine::general_purpose::STANDARD.encode(body)).unwrap().warnings
        };
        let twenty = warnings(20);
        assert_eq!(twenty.len(), 20);
        assert_eq!(twenty[19], "Line 20: not a share link");
        let more = warnings(21);
        assert_eq!(more.len(), 20);
        assert_eq!(more[..19], twenty[..19]);
        assert_eq!(more[19], "+2 more skipped lines");
    }

    #[test]
    fn stripping_link_authorities_preserves_other_link_and_list_content() {
        use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
        use serde_json::json;

        let client = json!({"usage": "encipherment", "certificate": ["client cert"], "key": ["client key"]});
        let extra = json!({"downloadSettings": {"security": "tls", "tlsSettings": {
            "disableSystemRoot": true, "serverName": "download.example", "certificates": [
                {"Usage": "Verify", "Certificate": ["test root"]}, client
            ]
        }}}).to_string();
        let prefix = "# A list\r\n  trojan://pw@example.com:443?security=tls&type=xhttp&extra=%7B%7D&%45xtra=";
        let suffix = "&future=value#First%20node  \r\ntrojan://pw@other.example:443#Second";
        let raw = format!("{prefix}{}{suffix}", utf8_percent_encode(&extra, NON_ALPHANUMERIC));
        let base64 = base64::engine::general_purpose::STANDARD;
        for encoded in [false, true] {
            let body = if encoded { base64.encode(&raw) } else { raw.clone() };
            let parsed = parse(&body).unwrap();
            let (count, stripped) = without_certificate_authorities(&body, &parsed).unwrap().unwrap();
            assert_eq!(count, 2);
            let clean = parse(&stripped).unwrap();
            assert!(without_certificate_authorities(&stripped, &clean).unwrap().is_none());
            let nodes = clean.nodes;
            assert_eq!(nodes[0].name, "First node");
            assert_eq!(nodes[1], parsed.nodes[1]);
            let crate::model::Transport::Xhttp { extra: Some(extra), .. } = &nodes[0].transport else { panic!("lost XHTTP options") };
            let tls = &extra["downloadSettings"]["tlsSettings"];
            assert_eq!(tls, &json!({"serverName": "download.example"}));
            let text = if encoded { String::from_utf8(base64.decode(stripped).unwrap()).unwrap() } else { stripped };
            assert!(text.starts_with(prefix) && text.ends_with(suffix), "{text}");
        }
    }

    #[test]
    fn local_review_refuses_certificates_outside_supported_outgoing_tls() {
        use serde_json::json;

        let tls = json!({"certificates": [{"certificate": ["test root"]}]});
        for stream in [
            json!({"network": "raw", "tlsSettings": tls}),
            json!({"network": "xhttp", "xhttpSettings": {"mode": "stream-one", "downloadSettings": {"security": "tls", "tlsSettings": tls}}}),
            json!({"network": "xhttp", "xhttpSettings": {"mode": "stream-one", "extra": {"downloadSettings": {"security": "tls", "tlsSettings": tls}}}}),
        ] {
            let raw = json!({"outbounds": [{"protocol": "trojan", "settings": {"address": "example.com", "port": 443, "password": "test"}, "streamSettings": stream}]}).to_string();
            let parsed = parse(&raw).unwrap();
            assert!(matches!(without_certificate_authorities(&raw, &parsed), Err(ParseError::XrayAuthorities)));
            assert_eq!(without_xray_certificate_authorities(&raw, parsed.format).unwrap().0, 1);
        }
    }

    #[test]
    fn inline_xhttp_options_are_kept_and_certificates_require_review() {
        let raw = r#"{"outbounds":[{"protocol":"trojan","settings":{"address":"a.example","port":443,"password":"pw"},
            "streamSettings":{"network":"xhttp","xhttpSettings":{"path":"/path","xPaddingBytes":"100-200",
                "downloadSettings":{"security":"tls","tlsSettings":{"serverName":"d.example","certificates":[{"certificate":["test root"]}]}}}}}]}"#;
        let parsed = parse(raw).unwrap();
        let (count, stripped) = without_certificate_authorities(raw, &parsed).unwrap().unwrap();
        assert_eq!(count, 1);
        for (profile, trusted) in [(parsed, true), (parse(&stripped).unwrap(), false)] {
            let out = crate::gen_xray::outbound(&profile.nodes[0]).unwrap();
            let x = &out["streamSettings"]["xhttpSettings"];
            assert_eq!(x["path"], "/path");
            assert_eq!(x["extra"]["xPaddingBytes"], "100-200");
            let tls = &x["extra"]["downloadSettings"]["tlsSettings"];
            assert_eq!(tls["serverName"], "d.example");
            assert_eq!(tls.get("certificates").is_some(), trusted);
        }
    }

    #[test]
    fn clash_merges_are_applied_before_listing_servers_and_groups() {
        let raw = "tpl: &tpl {type: hysteria2, port: 443, password: pw, up: 1 Gbps}\n\
            proxies: [{<<: *tpl, name: A, server: a.example}]\n\
            group: &group {type: select, proxies: [A]}\n\
            proxy-groups: [{<<: *group, name: Main}]";
        let parsed = parse(raw).unwrap();
        assert_eq!(clash::to_clash(&parsed.nodes[0])["up"], "1000 Mbps");
        assert_eq!(clash::groups(raw)[0].members, ["A"]);
    }

    #[test]
    fn names_unsuitable_as_rule_targets_still_match_saved_selections() {
        let p = parse("trojan://pw@a.example:443#Amsterdam%2C%20NL").unwrap();
        assert_eq!(p.nodes[0].name, "Amsterdam, NL");
        assert!(!crate::gen_mihomo::rule_server_name(&p.nodes[0].name));
    }

    #[test]
    fn names_for_generated_profiles_do_not_collide_with_groups() {
        let raw = ["Auto", "Proxy", "Fallback", "DIRECT", "REJECT", "Trojan (Auto)", "US · fastest"]
            .map(|name| format!("trojan://pw@a.example:443#{name}")).join("\n");
        let p = parse(&raw).unwrap();
        let mut names = std::collections::HashSet::new();
        for n in p.nodes {
            assert!(crate::gen_mihomo::rule_server_name(&n.name));
            assert!(names.insert(n.name));
        }
    }

    #[test]
    fn unsupported_transports_are_skipped_with_reasons() {
        let mut raw = "trojan://pw@a.example\nvless://id@a?type=kcp\nvless://id@a?type=quic\nvless://id@a?headerType=http".to_string();
        for opt in [r#""net":"kcp""#, r#""type":"http""#] {
            let data = format!(r#"{{"add":"a","port":443,"id":"u",{opt}}}"#);
            raw.push_str(&format!("\nvmess://{}", base64::engine::general_purpose::STANDARD.encode(data)));
        }
        let p = parse(&raw).unwrap();
        assert_eq!(p.nodes.len(), 1);
        assert_eq!(p.warnings.len(), 5);
    }

    #[test]
    fn singbox_list_and_scalar_fields_plugins_and_port_ranges() {
        let raw = r#"{"outbounds":[
            {"type":"trojan","server":"a","server_port":443,"password":"pw","tls":{"enabled":true,"alpn":"h2"},"transport":{"type":"ws","headers":{"Host":["cdn.example"]}}},
            {"type":"wireguard","server":"b","server_port":443,"private_key":"p","peer_public_key":"q","local_address":"10.0.0.1/32"},
            {"type":"shadowsocks","server":"c","server_port":443,"method":"aes-128-gcm","password":"p","plugin":"obfs-local","plugin_opts":"obfs=tls;obfs-host=cdn.example"},
            {"type":"hysteria2","server":"d","password":"pw","server_ports":["1000:2000","3000:4000"]},
            {"type":"vmess","server":"e","server_port":443,"uuid":"id","transport":{"type":"quic"}}
        ]}"#;
        let p = parse(raw).unwrap();
        assert_eq!(p.warnings.len(), 1);
        assert!(p.warnings[0].contains("unsupported"));
        let nodes: Vec<_> = p.nodes.iter().map(clash::to_clash).collect();
        assert_eq!(nodes[0]["ws-opts"]["headers"]["Host"], "cdn.example");
        assert_eq!(nodes[0]["alpn"][0], "h2");
        assert_eq!(nodes[1]["ip"], "10.0.0.1");
        assert_eq!(nodes[2]["plugin"], "obfs");
        assert_eq!(nodes[2]["plugin-opts"]["mode"], "tls");
        assert_eq!(nodes[3]["ports"], "1000-2000,3000-4000");
    }

    #[test]
    fn repeated_wireguard_addresses_survive_and_missing_addresses_are_skipped() {
        let conf = "[Interface]\nPrivateKey=p\nAddress=10.0.0.2/32\nAddress=fd00::2/128\n[Peer]\nPublicKey=q\nEndpoint=a.example:443";
        let n = clash::to_clash(&parse(conf).unwrap().nodes[0]);
        assert_eq!(n["ip"], "10.0.0.2");
        assert_eq!(n["ipv6"], "fd00::2");
        for skipped in ["wireguard://p@a.example:443?publickey=q\ntrojan://pw@b.example:443",
            "proxies:\n  - {name: W, type: wireguard, server: a.example, port: 443, private-key: p, public-key: q}\n  - {name: B, type: trojan, server: b.example, port: 443, password: pw}"] {
            let p = parse(skipped).unwrap();
            assert_eq!(p.nodes.len(), 1);
            assert!(p.warnings[0].contains("missing local address"));
        }
        // Xray itself fills in a missing `address`, but not an empty one.
        let xray = |address: &str| parse(&format!(r#"{{"outbounds":[{{"protocol":"wireguard","settings":{{"secretKey":"p",{address}"peers":[{{"publicKey":"q","endpoint":"a.example:443"}}]}}}}]}}"#));
        let n = clash::to_clash(&xray("").unwrap().nodes[0]);
        assert_eq!((n["ip"].as_str(), n["ipv6"].as_str()), (Some("10.0.0.1"), Some("fd59:7153:2388:b5fd::1")));
        assert_eq!(clash::to_clash(&xray(r#""address":["10.9.0.2/32"],"#).unwrap().nodes[0])["ip"], "10.9.0.2");
        assert!(xray(r#""address":[],"#).is_err());
    }

    #[test]
    fn clash_yaml() {
        let y = "mixed-port: 7890\nproxies:\n  - {name: A, type: trojan, server: a.example, port: 443, password: x}\n  - {name: B, type: snell, server: b, port: 1, psk: y}\nproxy-groups:\n  - {name: P, type: select, proxies: [A, B]}\nrules:\n  - MATCH,P\n";
        let p = parse(y).unwrap();
        assert_eq!(p.format, Format::Clash);
        assert_eq!(p.nodes.len(), 2);
    }

    #[test]
    fn singbox_json() {
        let j = r#"{"outbounds":[{"type":"selector","tag":"s"},{"type":"vless","tag":"V","server":"a","server_port":443,"uuid":"u","tls":{"enabled":true,"server_name":"x","reality":{"enabled":true,"public_key":"k","short_id":"1"}}},{"type":"direct","tag":"d"}]}"#;
        let p = parse(j).unwrap();
        assert_eq!(p.format, Format::SingBox);
        assert_eq!(p.nodes.len(), 1);
        assert!(p.nodes[0].tls.as_ref().unwrap().reality.is_some());
    }

    #[test]
    fn userinfo_and_title() {
        let u = parse_userinfo("upload=455727941; download=6174315083; total=1.073741824E11; expire=1798675200");
        assert_eq!(u.total, 107374182400);
        assert_eq!(u.expire, Some(1798675200));
        assert_eq!(decode_title("base64:0J/RgNC40LLQtdGC"), "Привет");
        assert_eq!(parse_userinfo("upload=1; expire=0").expire, None);
        assert_eq!(parse_userinfo("expire=253402300799").expire, Some(253_402_300_799), "the last day shown");
        assert_eq!(parse_userinfo("expire=253402300800").expire, None);
        assert_eq!(parse_userinfo("expire=18446744073709551615").expire, None, "not a negative number");
    }

    /// A WARP profile as wgcf writes it, and an Xray outbound Kova doesn't model.
    #[test]
    fn wireguard_conf_and_masque() {
        let conf = "[Interface]\nPrivateKey = cHJpdmF0ZWtleXByaXZhdGVrZXlwcml2YXRla2V5MDA9\nAddress = 172.16.0.2/32, 2606:4700:110:8a36::2/128\nDNS = 1.1.1.1\nMTU = 1280\n\n[Peer]\nPublicKey = bmXOC+F1FxEMF9dyiK2H5/1SUtzH0JuVo51h2wPfgyo=\nAllowedIPs = 0.0.0.0/0, ::/0\nEndpoint = engage.cloudflareclient.com:2408\n";
        let p = parse(conf).unwrap();
        assert_eq!(p.format, Format::WireGuard);
        let n = &p.nodes[0];
        assert_eq!((n.name.as_str(), n.server.as_str(), n.port), ("Cloudflare WARP", "engage.cloudflareclient.com", 2408));
        assert!(matches!(&n.protocol, crate::model::Protocol::Wireguard { addresses, mtu: Some(1280), .. } if addresses.len() == 2));
        assert_eq!(crate::clash::to_clash(n)["type"], "wireguard");

        let masque = r#"{"remarks":"WARP over MASQUE","outbounds":[{"tag":"proxy","protocol":"masque","settings":{"address":"162.159.198.2","port":443},"streamSettings":{"method":"masque","security":"tls"}}]}"#;
        let p = parse(masque).unwrap();
        let n = &p.nodes[0];
        assert_eq!((n.server.as_str(), n.port, n.protocol_label().as_str()), ("162.159.198.2", 443, "MASQUE"));
        assert!(!crate::compat::supports(crate::CoreKind::Mihomo, n) && crate::compat::supports(crate::CoreKind::Xray, n));
        let o = crate::gen_xray::outbound(n).unwrap();
        assert_eq!((o["tag"].as_str(), o["protocol"].as_str()), (Some("WARP over MASQUE"), Some("masque")));
    }
}

//! What a config Kova hands to Mihomo must never contain, whatever the profile said.
//! Shared by the property tests (`tests/properties.rs`) and the fuzz targets (`fuzz/`),
//! which include this file by path. The lists are written out here on purpose instead of
//! being taken from the generator: a key dropped from the generator's list by mistake
//! must fail these checks.

use std::net::SocketAddr;

use serde_yaml_ng::{Mapping, Value};

/// Top-level keys an imported profile never gets to set in the app's own config.
pub const STRIPPED: &[&str] = &[
    "port", "socks-port", "redir-port", "tproxy-port", "external-controller-tls", "external-controller-unix",
    "external-controller-pipe", "external-controller-cors", "external-doh-server", "external-ui", "external-ui-url",
    "external-ui-name", "authentication", "skip-auth-prefixes", "ss-config", "vmess-config", "tuic-server",
    "iptables", "interface-name", "routing-mark",
];

/// Top-level keys no config run with system rights may have.
pub const SERVICE_STRIPPED: &[&str] = &[
    "external-ui", "external-ui-url", "external-ui-name", "external-controller-tls", "external-controller-unix",
    "external-controller-pipe", "external-controller-cors", "external-doh-server", "ss-config", "vmess-config",
    "tuic-server", "iptables", "interface-name", "routing-mark",
];

const SMART_PROVIDERS: &[&str] = &["kova-learned-proxy", "kova-learned-direct", "kova-learned-proxy-ip", "kova-learned-direct-ip"];

const PROTECTED_FILES: &[&str] = &["geoip.dat", "geosite.dat", "country.mmdb", "geoip.metadb", "asn.mmdb", "geolite2-asn.mmdb", "config.yaml"];

/// The characters Mihomo's case-insensitive decoder takes for the same.
fn fold(key: &str) -> String {
    key.chars()
        .map(|c| match c {
            '\u{17f}' => 's',
            '\u{212a}' => 'k',
            c => c.to_ascii_lowercase(),
        })
        .collect()
}

/// The values of `m` that Mihomo would read as its setting `name`.
fn read_as<'a>(m: &'a Mapping, name: &str, dashes: bool) -> Vec<(&'a str, &'a Value)> {
    m.iter()
        .filter_map(|(k, v)| {
            let k = k.as_str()?;
            let folded = if dashes { fold(k).replace('_', "-") } else { fold(k) };
            (folded == name).then_some((k, v))
        })
        .collect()
}

/// The setting `name` of a section Mihomo reads without regard to case: at most one
/// spelling of it may be left, and that one canonical.
fn setting<'a>(m: &'a Mapping, name: &str, dashes: bool, out: &str) -> Option<&'a Value> {
    let found = read_as(m, name, dashes);
    assert!(found.len() <= 1, "`{name}` is left in several spellings:\n{out}");
    found.first().map(|(k, v)| {
        assert_eq!(*k, name, "`{name}` is left spelled `{k}`:\n{out}");
        *v
    })
}

fn no_merges_or_tags(v: &Value, out: &str) {
    match v {
        Value::Mapping(m) => {
            for (k, v) in m {
                assert_ne!(k.as_str(), Some("<<"), "a merge key is left:\n{out}");
                no_merges_or_tags(k, out);
                no_merges_or_tags(v, out);
            }
        }
        Value::Sequence(s) => s.iter().for_each(|v| no_merges_or_tags(v, out)),
        Value::Tagged(_) => panic!("a YAML tag is left:\n{out}"),
        _ => {}
    }
}

fn top(out: &str) -> Mapping {
    let doc: Value = serde_yaml_ng::from_str(out).unwrap_or_else(|e| panic!("the config can't be read back: {e}\n{out}"));
    no_merges_or_tags(&doc, out);
    match doc {
        Value::Mapping(m) => m,
        _ => panic!("the config is not a mapping:\n{out}"),
    }
}

fn loopback(address: &str) -> bool {
    address.parse::<SocketAddr>().is_ok_and(|a| a.ip().is_loopback())
}

fn loopback_host(host: &str) -> bool {
    host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

fn is_type(listener: &Mapping, kind: &str) -> bool {
    listener.get("type").and_then(Value::as_str).is_some_and(|t| t.eq_ignore_ascii_case(kind))
}

/// Listeners: no TUN of their own, masquerading only as a website, and on this computer
/// only where `local` says which of them must be.
fn listeners(doc: &Mapping, local: impl Fn(&Mapping) -> bool, out: &str) {
    let Some(Value::Sequence(entries)) = doc.get("listeners") else { return };
    for entry in entries {
        let Value::Mapping(m) = entry else { continue };
        for name in ["type", "listen", "users", "masquerade", "port", "proxy", "rule"] {
            setting(m, name, true, out);
        }
        assert!(!is_type(m, "tun"), "a TUN listener is left:\n{out}");
        if local(m) {
            let host = m.get("listen").and_then(Value::as_str);
            assert!(host.is_some_and(loopback_host), "a listener takes more than this computer:\n{out}");
        }
        if let Some(masquerade) = m.get("masquerade") {
            let url = masquerade.as_str().and_then(|u| u.split_once(':')).map(|(s, _)| s.to_ascii_lowercase());
            assert!(matches!(url.as_deref(), Some("http" | "https")), "masquerade is not a web address:\n{out}");
        }
    }
}

fn tunnels(doc: &Mapping, out: &str) {
    let Some(Value::Sequence(entries)) = doc.get("tunnels") else { return };
    for tunnel in entries {
        let address = match tunnel {
            Value::String(spec) => spec.split(',').nth(1),
            Value::Mapping(m) => m.get("address").and_then(Value::as_str),
            _ => None,
        };
        assert!(address.is_some_and(|a| loopback(a.trim())), "a tunnel takes more than this computer:\n{out}");
    }
}

/// Whether a provider's `path` could write over one of Kova's files.
fn protected(path: &str) -> bool {
    let last = path.rsplit(['/', '\\']).next().unwrap_or_default().trim_end_matches(['.', ' ']).to_ascii_lowercase();
    last.is_empty() || last.contains([':', '~']) || PROTECTED_FILES.contains(&last.as_str())
}

fn providers(doc: &Mapping, smart_paths: bool, out: &str) {
    for section in ["rule-providers", "proxy-providers"] {
        let Some(Value::Mapping(entries)) = doc.get(section) else { continue };
        for (name, p) in entries {
            let Value::Mapping(p) = p else { continue };
            let kind = setting(p, "type", false, out).and_then(Value::as_str);
            let Some(path) = setting(p, "path", false, out) else { continue };
            // Kova's own learned lists, which the service takes in exactly this shape.
            let learned = smart_paths
                && section == "rule-providers"
                && kind == Some("http")
                && name.as_str().is_some_and(|n| SMART_PROVIDERS.contains(&n) && path.as_str() == Some(format!("./{n}.txt").as_str()))
                && p.get("url").and_then(Value::as_str).is_some_and(|u| u.starts_with("http://127.0.0.1:"));
            if learned {
                continue;
            }
            assert!(matches!(kind, Some("file" | "inline")), "a downloading provider chose its own path:\n{out}");
            assert!(!path.as_str().is_some_and(protected), "a provider's path names one of Kova's files:\n{out}");
        }
    }
}

/// `out` is what `merge_clash` made of a subscription with a controller on
/// 127.0.0.1:`port` with `secret`, and with LAN sharing as `allow_lan` says. Not for
/// configs with smart routing on, whose providers Kova adds itself.
pub fn merged(out: &str, allow_lan: bool, port: u16, secret: &str) {
    let doc = top(out);
    for (_, section) in read_as(&doc, "tls", false) {
        let Value::Mapping(tls) = section else { continue };
        for name in ["custom-certifactes", "custom-certificates"] {
            assert!(read_as(tls, name, false).is_empty(), "the subscription adds a certificate authority:\n{out}");
        }
    }
    for k in STRIPPED {
        // With LAN sharing on Kova asks other devices for its own login.
        if allow_lan && (*k == "authentication" || *k == "skip-auth-prefixes") {
            continue;
        }
        assert!(!doc.contains_key(*k), "`{k}` is left:\n{out}");
    }
    assert_eq!(doc.get("external-controller").and_then(Value::as_str), Some(format!("127.0.0.1:{port}").as_str()), "{out}");
    assert_eq!(doc.get("secret").and_then(Value::as_str), Some(secret), "{out}");
    assert_eq!(doc.get("allow-lan").and_then(Value::as_bool), Some(allow_lan), "{out}");
    assert_eq!(doc.get("geo-auto-update").and_then(Value::as_bool), Some(false), "{out}");
    // TUN is Kova's: the profile's own never turns it on.
    assert_eq!(doc.get("tun").and_then(|t| t.get("enable")).and_then(Value::as_bool), Some(false), "{out}");
    if !allow_lan {
        assert_eq!(doc.get("bind-address").and_then(Value::as_str), Some("127.0.0.1"), "{out}");
        if let Some(listen) = doc.get("dns").and_then(|d| d.get("listen")).and_then(Value::as_str) {
            assert!(listen.starts_with("127.0.0.1:"), "the DNS server takes more than this computer:\n{out}");
        }
    }
    listeners(&doc, |m| !allow_lan || is_type(m, "tunnel"), out);
    tunnels(&doc, out);
    providers(&doc, false, out);
}

/// `out` is what `sanitize_for_service` accepted.
pub fn for_service(out: &str) {
    let doc = top(out);
    for k in SERVICE_STRIPPED {
        assert!(!doc.contains_key(*k), "`{k}` is left for the service:\n{out}");
    }
    let port = doc.get("external-controller").and_then(Value::as_str).and_then(|c| c.strip_prefix("127.0.0.1:")).and_then(|p| p.parse::<u16>().ok());
    assert!(port.is_some_and(|p| p != 0), "the controller is not on this computer:\n{out}");
    assert!(doc.get("secret").and_then(Value::as_str).is_some_and(|s| s.len() >= 16), "no secret:\n{out}");
    assert_eq!(doc.get("geo-auto-update").and_then(Value::as_bool), Some(false), "{out}");
    if let Some(Value::Mapping(ntp)) = doc.get("ntp") {
        assert_eq!(ntp.get("write-to-system").and_then(Value::as_bool), Some(false), "the config may set the clock:\n{out}");
    }
    listeners(&doc, |m| is_type(m, "tunnel"), out);
    tunnels(&doc, out);
    providers(&doc, true, out);
}

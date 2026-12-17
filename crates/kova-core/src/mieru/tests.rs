use base64::{Engine as _, engine::general_purpose::STANDARD};
use proptest::prelude::*;
use serde_json::json;

use super::MAX_BINDINGS;
use crate::clash;
use crate::gen_mihomo::{Bridges, from_nodes, merge_clash, sanitize_for_service};
use crate::links::{parse_link, to_link};
use crate::model::Protocol;
use crate::subscription::{self, Format, ParseError};
use crate::{CorePreference, RuntimeOptions, compat};

const ONE: &str = "mierus://alice:secret@server.example?profile=My+Profile&port=443&protocol=TCP";
const PAIRS: &str = "mierus://user:pass@127.0.0.1?profile=Example&port=443&port=8000-8010&protocol=TCP&protocol=UDP&mtu=1400";

#[test]
fn plain_and_base64_subscriptions_expand_in_place() {
    let list = format!("{ONE}\n{PAIRS}\n{ONE}#My%20Profile%202\n{ONE}\n{ONE}");
    for body in [&list, &STANDARD.encode(&list)] {
        let parsed = subscription::parse(body).unwrap();
        assert_eq!(parsed.format, Format::Links);
        assert!(parsed.warnings.is_empty());
        let names: Vec<_> = parsed.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["My Profile", "Example:443/TCP", "Example:8000-8010/UDP", "My Profile 2", "My Profile 3", "My Profile 4"]);
        assert_eq!(parsed.nodes[2].port, 8000);
        assert_eq!(clash::to_clash(&parsed.nodes[2]), json!({
            "name": "Example:8000-8010/UDP", "type": "mieru", "server": "127.0.0.1",
            "username": "user", "password": "pass", "udp": true, "transport": "UDP", "port-range": "8000-8010"
        }));
    }
    assert!(parse_link(PAIRS).unwrap_err().to_string().contains("multiple bindings"));
    assert!(to_link(&parse_link(ONE).unwrap()).is_none());
}

#[test]
fn keeps_options_in_generated_native_and_service_yaml() {
    // TrafficPattern with seed 7936 and unlockAll set, including an escaped '+'.
    let link = concat!(
        "mierus://u%3As+er:p%40ss%2F%3F%23@[2001:db8::1]?profile=p&port=42-65535&protocol=UDP&mtu=0",
        "&multiplexing=MULTIPLEXING_MIDDLE&handshake-mode=HANDSHAKE_NO_WAIT&traffic-pattern=CIA%2BEAE%3D#My%20Name"
    );
    let expected = json!({
        "name": "My Name", "type": "mieru", "server": "2001:db8::1", "port-range": "42-65535",
        "username": "u:s+er", "password": "p@ss/?#", "transport": "UDP", "udp": true,
        "multiplexing": "MULTIPLEXING_MIDDLE", "handshake-mode": "HANDSHAKE_NO_WAIT", "traffic-pattern": "CIA+EAE="
    });
    let node = parse_link(link).unwrap();
    assert_eq!(node.port, 42);
    assert!(node.udp);
    assert!(matches!(&node.protocol, Protocol::Other { kind, raw } if kind == "mieru" && *raw == expected));

    let opts = RuntimeOptions { secret: "0123456789abcdef0123".into(), ..Default::default() };
    let nodes = [node];
    let plan = compat::plan(&nodes, CorePreference::Auto);
    let generated = from_nodes(&nodes, &plan, &Bridges::new(), &opts);
    let native = format!("proxies:\n  - {expected}\n");
    let merged = merge_clash(&native, &opts).unwrap();
    for yaml in [&native, &generated, &merged, &sanitize_for_service(&generated).unwrap(), &sanitize_for_service(&merged).unwrap()] {
        let parsed = subscription::parse(yaml).unwrap();
        assert_eq!(parsed.format, Format::Clash);
        assert_eq!(parsed.nodes, nodes);
        assert_eq!(clash::to_clash(&parsed.nodes[0]), expected);
    }
}

#[test]
fn rejects_invalid_authorities_and_counts_decoded_bytes() {
    for authority in [
        "h", "user@h", "u:@h", ":p@h", "u:p@", "u:p@h:443", "u:p@h:", "u:p@[::1]:443", "u:p@::1",
        "u:p@[localhost]", "u:p@[::1]x", "u:p@a..b", "u:p@-a", "u:p@127.0.0.999", "u:p@h/x", "u:p@a@b",
        "u:p%@h", "u:%fg@h", "u:%FF@h", "u:%0A@h", "u:p@some host",
    ] {
        assert!(parse_link(&format!("mierus://{authority}?profile=p&port=1&protocol=UDP")).is_err());
    }
    let exact = "%C3%A9".repeat(32);
    let valid = format!("mierus://{exact}:{exact}@[::1]?profile=x&port=65535&protocol=TCP");
    assert!(parse_link(&valid).is_ok());
    assert!(parse_link(&valid.replace('@', "x@")).is_err());
    assert!(parse_link(&valid.replace("://", "://x")).is_err());
}

#[test]
fn each_port_number_has_at_most_five_digits() {
    for spec in ["000001", "000001-2", "1-000002", "00000000000000000000000001-9"] {
        let link = ONE.replace("443", spec);
        assert!(matches!(subscription::parse(&link), Err(ParseError::ShareLink { scheme: "Mieru", reason }) if reason.contains("invalid port")));
    }
    let node = parse_link(&ONE.replace("443", "00001-00002")).unwrap();
    assert_eq!(node.port, 1);
    assert_eq!(clash::to_clash(&node)["port-range"], "00001-00002");
}

#[test]
fn invalid_queries_reject_the_whole_line() {
    for query in [
        "port=1&protocol=TCP", "profile=&port=1&protocol=TCP", "profile=p", "profile=p&port=1", "profile=p&protocol=TCP",
        "profile=p&port=0&protocol=TCP", "profile=p&port=65536&protocol=TCP", "profile=p&port=443&protocol=tcp",
        "profile=p&port=443&protocol=QUIC", "profile=p&port=1&port=2&protocol=UDP", "profile=p&port=1&protocol=UDP&protocol=TCP",
    ] {
        assert!(matches!(subscription::parse(&format!("mierus://u:p@h?{query}")), Err(ParseError::ShareLink { scheme: "Mieru", .. })));
    }
    for extra in [
        "&profile=p", "&%70rofile=p", "&mtu=0&mtu=0", "&port=2-1&protocol=TCP", "&port=0-1&protocol=UDP",
        "&port=1-65536&protocol=UDP", "&port=1-2-3&protocol=UDP", "&port=%2B1&protocol=TCP", "&port=3&protocol=bad",
        "&multiplexing=LOW", "&multiplexing=MULTIPLEXING_LOW&multiplexing=MULTIPLEXING_OFF",
        "&handshake-mode=STANDARD", "&handshake-mode=HANDSHAKE_DEFAULT&handshake-mode=HANDSHAKE_STANDARD",
        "&traffic-pattern=", "&traffic-pattern=CA", "&traffic-pattern=CA-_", "&traffic-pattern=CIA+EAE=",
        "&traffic-pattern=CA==", "&traffic-pattern=AAAA", "&traffic-pattern=GgII", "&traffic-pattern=CAI=&traffic-pattern=CAI=",
        "&dialer-proxy=other", "&udp=false", "&type=http", "&bad", "#%GG",
    ] {
        let body = format!("{ONE}{extra}\n{ONE}");
        let parsed = subscription::parse(&body).unwrap();
        assert_eq!(parsed.nodes.len(), 1, "{extra}");
        assert_eq!(parsed.warnings.len(), 1, "{extra}");
    }
}

#[test]
fn sole_error_and_mixed_list_warnings_never_quote_secrets() {
    for (link, detail) in [
        (format!("{ONE}&mtu=1234"), "unsupported MTU"),
        ("MiErU://secret".to_string(), "full mieru://"),
        (format!("{ONE}&handshake-mode=secret"), "handshake mode"),
        (ONE.replace("alice", "alice%ZZ"), "percent escape"),
    ] {
        let raw = format!("# header\n\n  {link}\n # footer");
        for body in [&raw, &STANDARD.encode(&raw)] {
            let err = subscription::parse(body).unwrap_err();
            assert!(matches!(err, ParseError::ShareLink { scheme: "Mieru", .. }));
            let message = err.to_string();
            assert!(message.starts_with("invalid Mieru link: "));
            assert!(message.contains(detail));
            assert!(!message.contains("secret") && !message.contains("alice"));
        }
        let mixed = format!("trojan://pw@h:443#ok\n{raw}\nmierus:/alice:secret@h\nsecret://bad");
        let parsed = subscription::parse(&mixed).unwrap();
        assert_eq!(parsed.nodes.len(), 1);
        assert_eq!(parsed.warnings.len(), 3);
        assert!(parsed.warnings[0].contains(detail));
        assert!(parsed.warnings.iter().all(|w| !w.contains("secret") && !w.contains("alice")));
    }
    for bad in ["nonsense", "ssr://abc", "vless://@:443", "mieru://bad\nbad"] {
        assert!(matches!(subscription::parse(bad), Err(ParseError::Empty)));
    }
}

#[test]
fn traffic_pattern_rotations_and_optional_nonce_bounds() {
    for pattern in ["MgUIARDwAQ==", "IgQIARgJ", "IgQIASAH", "IgYIARgJIAk="] {
        let node = parse_link(&format!("{ONE}&traffic-pattern={pattern}")).unwrap();
        assert_eq!(clash::to_clash(&node)["traffic-pattern"], pattern);
    }
    for pattern in ["MgQIARAR", "IgYIARgJIAE=", "IgQIARgN", "IgQIASAN"] {
        assert!(parse_link(&format!("{ONE}&traffic-pattern={pattern}")).is_err());
    }
}

#[test]
fn expansion_limits_apply_to_whole_lines_and_across_the_list() {
    let bindings = "&port=80&protocol=UDP".repeat(MAX_BINDINGS - 1);
    let full = format!("{ONE}{bindings}");
    for too_big in [
        format!("{full}&port=1&protocol=TCP"),
        format!("{full}#{}", "a".repeat(4096)),
        full.replace("My+Profile", &"b".repeat(4096)),
        format!("{full}&traffic-pattern={}", STANDARD.encode([8, 1].repeat(2048))),
    ] {
        let error = subscription::parse(&too_big).unwrap_err();
        assert!(matches!(error, ParseError::ShareLink { scheme: "Mieru", reason } if reason.starts_with("too many") || reason.starts_with("too much")));
    }
    let raw = format!("{}\ntrojan://test@example.org:443#last", format!("{full}\n").repeat(70));
    let parsed = subscription::parse(&raw).unwrap();
    assert!(!parsed.warnings.is_empty());
    assert!(parsed.warnings.iter().all(|w| w.contains("too much data")));
    assert_eq!(parsed.nodes.len(), (70 - parsed.warnings.len()) * MAX_BINDINGS + 1);
    assert!(parsed.nodes.len() <= 4097);
    assert_eq!(parsed.nodes.last().unwrap().name, "last");
}

#[test]
fn expanded_ports_are_charged_per_binding_and_per_accepted_line() {
    let full = ONE.replace("443", "1-65535");
    let parsed = subscription::parse(&full).unwrap();
    assert_eq!(parsed.nodes.len(), 1);
    assert_eq!(parsed.nodes[0].port, 1);
    assert_eq!(clash::to_clash(&parsed.nodes[0])["port-range"], "1-65535");

    let half = ONE.replace("443", "1-32768");
    for link in [format!("{full}&port=1&protocol=UDP"), format!("{half}&port=1-32768&protocol=TCP")] {
        assert!(matches!(subscription::parse(&link), Err(ParseError::ShareLink { scheme: "Mieru", reason }) if reason.contains("too many ports")));
    }

    // One slot left after the first two overlapping ranges. Reject the entire
    // two-binding line and leave that slot for the following single port.
    let almost_half = ONE.replace("443", "2-32768");
    let body = format!("{almost_half}\n{almost_half}\n{ONE}&port=1&protocol=UDP\n{ONE}#last\n{ONE}");
    for input in [&body, &STANDARD.encode(&body)] {
        let parsed = subscription::parse(input).unwrap();
        assert_eq!(parsed.nodes.len(), 3);
        assert_eq!(parsed.nodes[2].name, "last");
        assert_eq!(parsed.warnings.len(), 2);
        assert!(parsed.warnings.iter().all(|w| w.contains("too many ports")));
    }
    let repeated = subscription::parse(&format!("{full}\n{full}")).unwrap();
    assert_eq!(repeated.nodes.len(), 1);
    assert_eq!(repeated.warnings.len(), 1);

    // Native Clash keeps its own names and ranges, even over the simple-link limit.
    let native = "proxies:\n  - {name: Auto, type: mieru, server: h, port-range: 1-65535, transport: UDP}\n  - {name: Proxy, type: mieru, server: h, port-range: 1-65535, transport: TCP}";
    let parsed = subscription::parse(native).unwrap();
    assert_eq!(parsed.nodes.len(), 2);
    assert_eq!(parsed.nodes[0].name, "Auto");
    assert_eq!(parsed.nodes[0].transport_label(), "UDP");
    assert_eq!(parsed.nodes[1].transport_label(), "TCP");
    assert!(parsed.warnings.is_empty());
}

#[test]
fn reserved_profiles_and_fragments_get_usable_mihomo_names() {
    for name in [
        "Auto", "proxy", "Fallback", "DIRECT", "REJECT", "REJECT-DROP", "PASS", "PASS-RULE", "COMPATIBLE", "GLOBAL",
        "Kova%20anti-DPI", "country:DE", "DE%20%C2%B7%20fastest", "A%2CB",
    ] {
        for link in [ONE.replace("My+Profile", name), format!("{ONE}#{name}")] {
            let node = parse_link(&link).unwrap();
            assert!(crate::gen_mihomo::rule_server_name(&node.name));
            assert_eq!(clash::to_clash(&node)["name"], node.name);
        }
    }
    let list = format!("{ONE}#Auto\n{ONE}#Auto\n{PAIRS}#country:US");
    let parsed = subscription::parse(&list).unwrap();
    assert_eq!(parsed.nodes.len(), 4);
    assert_ne!(parsed.nodes[0].name, parsed.nodes[1].name);
    assert!(parsed.nodes.iter().all(|n| crate::gen_mihomo::rule_server_name(&n.name)));
}

proptest! {
    #[test]
    fn pairs_retain_order_range_and_transport(
        bindings in prop::collection::vec((1u16..=u16::MAX, prop::option::of(1u16..=u16::MAX), any::<bool>()), 1..16),
    ) {
        let mut link = String::from("mierus://a:b@example.org?profile=Example");
        let mut expected = Vec::new();
        let mut width = 0usize;
        for (p, end, udp) in bindings {
            width += usize::from(p.abs_diff(end.unwrap_or(p))) + 1;
            let first = p.min(end.unwrap_or(p));
            let spec = end.map_or_else(|| p.to_string(), |q| format!("{first}-{}", p.max(q)));
            let transport = if udp { "UDP" } else { "TCP" };
            link.push_str(&format!("&port={spec}"));
            expected.push((first, spec, transport));
        }
        for (_, _, transport) in &expected {
            link.push_str(&format!("&protocol={transport}"));
        }
        link.push_str("#Label");
        if width > usize::from(u16::MAX) {
            let error = subscription::parse(&link).unwrap_err();
            let over_limit = matches!(error, ParseError::ShareLink { scheme: "Mieru", reason } if reason.contains("too many ports"));
            prop_assert!(over_limit);
            return Ok(());
        }
        let parsed = subscription::parse(&link).unwrap();
        prop_assert_eq!(parsed.nodes.len(), expected.len());
        prop_assert_eq!(parse_link(&link).is_ok(), expected.len() == 1);
        for (node, (first, spec, transport)) in parsed.nodes.iter().zip(expected) {
            let raw = clash::to_clash(node);
            prop_assert_eq!(node.port, first);
            prop_assert_eq!(node.transport_label(), transport);
            prop_assert_eq!(raw["transport"].as_str(), Some(transport));
            if spec.contains('-') {
                prop_assert!(raw.get("port").is_none());
                prop_assert_eq!(raw["port-range"].as_str(), Some(spec.as_str()));
            } else {
                prop_assert!(raw.get("port-range").is_none());
                prop_assert_eq!(raw["port"].as_u64(), Some(u64::from(first)));
            }
            prop_assert_eq!(clash::from_clash(&raw).unwrap().port, first);
        }
    }
}

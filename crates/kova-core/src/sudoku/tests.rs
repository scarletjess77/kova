use base64::{Engine as _, engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}};
use proptest::prelude::*;
use serde_json::{Value, json};

use super::{MAX_LINK_BYTES, MAX_ROTATION, MAX_TABLES};
use crate::gen_mihomo::{Bridges, from_nodes, merge_clash, rule_server_name, sanitize_for_service};
use crate::links::{parse_link, to_link};
use crate::model::Protocol;
use crate::subscription::{self, Format, ParseError};
use crate::{CoreKind, CorePreference, RuntimeOptions, clash, compat};

fn encoded(payload: &str) -> String {
    format!("sudoku://{}", URL_SAFE_NO_PAD.encode(payload))
}

fn link(options: Value) -> String {
    let mut payload = json!({"h":"edge.example","p":443,"k":"client-secret"});
    for (field, value) in options.as_object().unwrap() {
        payload[field] = value.clone();
    }
    encoded(&payload.to_string())
}

#[test]
fn short_link_defaults_are_explicit_and_local_settings_stay_local() {
    for options in [json!({}), json!({"n":"  ","m":1080,"e":"","a":"","x":false,"hd":false})] {
        let node = parse_link(&link(options)).unwrap();
        assert_eq!(clash::to_clash(&node), json!({
            "name":"edge.example:443","type":"sudoku","server":"edge.example","port":443,
            "key":"client-secret","udp":true,"table-type":"prefer_entropy","aead-method":"none",
            "enable-pure-downlink":true,"padding-min":5,"padding-max":15,
            "http-mask":true,"http-mask-mode":"legacy","http-mask-tls":false,"multiplex":"off"
        }));
        assert!(to_link(&node).is_none());
    }
}

#[test]
fn advanced_options_survive_native_generated_and_service_yaml() {
    let input = link(json!({
        "n":"  Rotation  ","h":"2001:db8::1","p":65535,"k":"  client:/+?=  ","m":7890,
        "a":"up_ascii_down_entropy","e":"chacha20-poly1305","x":true,
        "t":"xpxvvpvv","ts":["xpxvvpvv","vvppxxvv"],
        "hm":"ws","ht":true,"hh":"cdn.example:8443","hx":"on","hy":"api_1-v2"
    }));
    let expected = json!({
        "name":"Rotation","type":"sudoku","server":"2001:db8::1","port":65535,
        "key":"  client:/+?=  ","udp":true,"table-type":"up_ascii_down_entropy",
        "aead-method":"chacha20-poly1305","enable-pure-downlink":false,
        "padding-min":5,"padding-max":15,"custom-table":"xpxvvpvv","custom-tables":["xpxvvpvv","vvppxxvv"],
        "http-mask":true,"http-mask-mode":"ws","http-mask-tls":true,"http-mask-host":"cdn.example:8443",
        "multiplex":"on","path-root":"api_1-v2"
    });
    let nodes = [parse_link(&input).unwrap()];
    assert!(matches!(&nodes[0].protocol, Protocol::Other { kind, raw } if kind == "sudoku" && *raw == expected));
    let plan = compat::plan(&nodes, CorePreference::Auto);
    assert_eq!(plan.front, CoreKind::Mihomo);
    assert!(plan.dropped.is_empty() && plan.bridged.is_empty() && plan.shoes.is_empty());
    assert_eq!(plan, compat::plan(&nodes, CorePreference::Mihomo));
    assert_eq!(compat::plan(&nodes, CorePreference::Xray).dropped[0].0, "Rotation");

    let opts = RuntimeOptions { secret: "0123456789abcdef0123".into(), ..Default::default() };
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
fn rejects_malformed_payloads_and_never_quotes_input() {
    for input in [
        "sudoku://".into(), "sudoku://+/client-secret".into(), format!("{}=", link(json!({}))),
        format!("{}#name", link(json!({}))), link(json!({"k":"a".repeat(MAX_LINK_BYTES)})),
        encoded("not JSON"), encoded(r#"["edge.example",443,"client-secret"]"#),
        encoded(r#"{"h":"h","p":443}"#), encoded(r#"{"k":"client-secret","p":443}"#),
        encoded(r#"{"h":"h","k":"client-secret"}"#), encoded(r#"{"h":"h","p":1,"k":"client-secret","k":"other"}"#),
        encoded(r#"{"h":"h","p":1,"k":"client-secret","e":"none","\u0065":"aes-128-gcm"}"#),
        link(json!({"client-secret":true})), link(json!({"e":"client-secret"})),
    ] {
        let err = parse_link(&input).unwrap_err().to_string();
        assert!(err.starts_with("invalid Sudoku link: "));
        assert!(!err.contains("client-secret") && !err.contains(&input));
        let body = format!("# header\n  {input}\n# footer");
        for text in [&body, &STANDARD.encode(&body)] {
            let error = subscription::parse(text).unwrap_err();
            assert!(matches!(error, ParseError::ShareLink { scheme: "Sudoku", .. }));
            assert_eq!(error.to_string(), err);
        }
    }
}

#[test]
fn rejects_invalid_endpoints_types_and_unsupported_options() {
    for host in ["", " ", "u@h", "host:80", "https://h", "-host", "a..b", "h/x", "127.0.0.999", "a b", "[bad]", "x\r\nY"] {
        for field in ["h", "hh"] {
            if field == "hh" && matches!(host, "" | "host:80") {
                continue;
            }
            assert!(parse_link(&link(json!({(field):host}))).is_err(), "{field} {host}");
        }
    }
    for options in [
        json!({"p":0}), json!({"p":-1}), json!({"p":65536}), json!({"p":443.0}), json!({"p":"443"}),
        json!({"k":""}), json!({"k":"   "}), json!({"k":true}), json!({"n":"bad\nname"}), json!({"n":null}),
        json!({"m":"1080"}), json!({"m":65536}), json!({"x":1}), json!({"hd":"false"}), json!({"ht":null}),
        json!({"e":null}), json!({"a":"other"}), json!({"hm":"http"}), json!({"hx":"yes"}),
        json!({"hh":"h:0"}), json!({"hh":"h:65536"}), json!({"hh":"h:"}), json!({"hh":"h:1:2"}),
        json!({"hy":"one/two"}), json!({"hy":".."}), json!({"hy":"/"}), json!({"hy":"%2f"}),
        json!({"t":"xpxvvpvx"}), json!({"ts":["xpxvvpvv",""]}), json!({"ts":"xpxvvpvv"}),
        json!({"ts":[null]}), json!({"dialer-proxy":"other"}), json!({"type":"http"}),
        json!({"udp":false}), json!({"skip-cert-verify":true}), json!({"local_port":1080}),
    ] {
        assert!(parse_link(&link(options.clone())).is_err(), "{options}");
    }
}

#[test]
fn mixed_lists_keep_order_and_make_names_usable() {
    let first = link(json!({"n":" Auto "})).replacen("sudoku", "SuDoKu", 1);
    let bad = link(json!({"e":"client-secret"}));
    assert!(matches!(subscription::parse(&format!("{bad}\nmieru://bad")), Err(ParseError::Empty)));
    let last = link(json!({"h":"::1","hh":"[::1]:443","hd":true}));
    let list = format!("{first}\n{bad}\ntrojan://pw@h:443#Sudoku%20(Auto)%202\n{first}\n{last}");
    for text in [&list, &STANDARD.encode(&list)] {
        let parsed = subscription::parse(text).unwrap();
        assert_eq!(parsed.format, Format::Links);
        assert_eq!(parsed.warnings.len(), 1);
        assert!(parsed.warnings[0].starts_with("Line 2: invalid Sudoku link: "));
        assert!(!parsed.warnings[0].contains("client-secret") && !parsed.warnings[0].contains(&bad));
        let names: Vec<_> = parsed.nodes.iter().map(|n| n.name.as_str()).collect();
        assert_eq!(names, ["Sudoku (Auto)", "Sudoku (Auto) 2", "Sudoku (Auto) 3", "[::1]:443"]);
        assert_eq!(clash::to_clash(&parsed.nodes[2])["name"], names[2]);
        assert_eq!(clash::to_clash(&parsed.nodes[3])["http-mask"], false);
        assert!(subscription::without_xray_certificate_authorities(text, Format::Links).is_none());
    }
    for name in ["DIRECT", "country:UK", "DE · fastest", "A,B", "Proxy", "Kova anti-DPI"] {
        let node = parse_link(&link(json!({"n":name}))).unwrap();
        assert!(rule_server_name(&node.name));
    }
}

#[test]
fn custom_tables_validate_like_mihomo_and_keep_original_spelling() {
    for pattern in ["XPXVVPVV", "xpxv vpvv", "\t XpXv  VpVv \t"] {
        let input = link(json!({"t":pattern,"ts":["vvppxxvv",pattern]}));
        let raw = clash::to_clash(&parse_link(&input).unwrap());
        assert_eq!(raw["custom-table"], pattern);
        assert_eq!(raw["custom-tables"], json!(["vvppxxvv", pattern]));
    }
    for pattern in ["xpxv\tvpvv", "XPXV VPVX"] {
        assert!(parse_link(&link(json!({"t":pattern}))).is_err());
        assert!(parse_link(&link(json!({"ts":["vvppxxvv",pattern]}))).is_err());
    }
}

#[test]
fn limits_rotation_across_repeated_links_and_only_charges_accepted_nodes() {
    let rotation = |count| link(json!({"ts":vec!["xpxvvpvv"; count]}));
    assert!(parse_link(&rotation(MAX_ROTATION + 1)).is_err());
    let full = format!("{}\n", rotation(MAX_ROTATION)).repeat(MAX_TABLES / MAX_ROTATION);
    let bad = link(json!({"hy":"bad/path"}));
    let parsed = subscription::parse(&format!("{bad}\n{full}{}\ntrojan://pw@h:443#last", rotation(2))).unwrap();
    assert_eq!(parsed.nodes.len(), MAX_TABLES / MAX_ROTATION + 1);
    assert_eq!(parsed.nodes.last().unwrap().name, "last");
    assert_eq!(parsed.warnings.len(), 2);
    assert!(parsed.warnings[1].contains("too many Sudoku tables"));
}

proptest! {
    #[test]
    fn short_options_map_without_changing_flags(
        port in 1u16..=u16::MAX, packed in any::<bool>(), disabled in any::<bool>(), tls in any::<bool>(),
        ascii in prop::sample::select(vec!["ascii", "entropy", "up_ascii_down_entropy", "up_entropy_down_ascii"]),
        cipher in prop::sample::select(vec!["none", "aes-128-gcm", "chacha20-poly1305"]),
        mode in prop::sample::select(vec!["legacy", "stream", "poll", "auto", "ws"]),
        mux in prop::sample::select(vec!["off", "auto", "on"]),
    ) {
        let input = link(json!({"p":port,"x":packed,"hd":disabled,"ht":tls,"a":ascii,"e":cipher,"hm":mode,"hx":mux}));
        let node = parse_link(&input).unwrap();
        let raw = clash::to_clash(&node);
        let table = match ascii { "ascii" => "prefer_ascii", "entropy" => "prefer_entropy", other => other };
        prop_assert_eq!(node.port, port);
        prop_assert_eq!(raw["enable-pure-downlink"].as_bool(), Some(!packed));
        prop_assert_eq!(raw["http-mask"].as_bool(), Some(!disabled));
        prop_assert_eq!(raw["http-mask-tls"].as_bool(), Some(tls));
        prop_assert_eq!(raw["table-type"].as_str(), Some(table));
        prop_assert_eq!(raw["aead-method"].as_str(), Some(cipher));
        prop_assert_eq!(raw["http-mask-mode"].as_str(), Some(mode));
        prop_assert_eq!(raw["multiplex"].as_str(), Some(mux));
    }

    #[test]
    fn table_layout_requires_two_x_two_p_and_four_v(pattern in "[xpv]{8}") {
        let mut bytes = pattern.as_bytes().to_vec();
        bytes.sort_unstable();
        let valid = bytes.as_slice() == b"ppvvvvxx";
        let input = link(json!({"t":pattern}));
        prop_assert_eq!(parse_link(&input).is_ok(), valid);
    }
}

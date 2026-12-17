use base64::{Engine as _, engine::general_purpose::STANDARD};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::json;

use crate::gen_mihomo::{Bridges, from_nodes};
use crate::links::{self, parse_link};
use crate::model::Protocol;
use crate::subscription::{self, Format, ParseError};
use crate::{CoreKind, CorePreference, RuntimeOptions, clash, compat, gen_xray};

// Public test vectors only. The client uses scalar one, the independent server point is 2G.
const SEC1: &str = "MHcCAQEEIAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAABoAoGCCqGSM49AwEHoUQDQgAEaxfR8uEsQkf4vOblY6RA8ncDfYEt6zOg9KE5RdiYwpZP40Li/hp/m47n60p8D54WK84zV2sxXs7LtkBoN79R9Q==";
const PKCS8: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAGhRANCAARrF9Hy4SxCR/i85uVjpEDydwN9gS3rM6D0oTlF2JjClk/jQuL+Gn+bjufrSnwPnhYrzjNXazFezsu2QGg3v1H1";
const SPKI: &str = "MFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEfPJ7GI0DT36KUjgDBLUaw8CJaeJ38hs1pgtI/EdmmXgHd1UQ247QQCk9msafdDDbun2t5jzpgimeBLedInhz0Q==";
const TOKEN: &str = "YWxpY2VAZXhhbXBsZS50ZXN0On5+OnNlY3JldA==";
const ENDPOINT: &str = "edge.example:443?type=masque&security=tls";

fn escaped(text: &str) -> String {
    utf8_percent_encode(text, NON_ALPHANUMERIC).to_string()
}

fn basic() -> String {
    format!("masque://{ENDPOINT}&headers=%7B%22Authorization%22%3A%22Basic%20{TOKEN}%22%7D")
}

fn warp(key: &str) -> String {
    format!("masque://{key}@{ENDPOINT}&publickey={SPKI}&address=192.0.2.1/32")
}

fn rejected(link: &str) {
    let error = subscription::parse(link).unwrap_err();
    assert!(matches!(error, ParseError::ShareLink { scheme: "MASQUE", .. }));
    let mixed = subscription::parse(&format!("{link}\ntrojan://pw@other.example:443#ok")).unwrap();
    assert_eq!(mixed.nodes.len(), 1);
    assert_eq!(mixed.nodes[0].name, "ok");
    assert_eq!(mixed.warnings, [format!("Line 1: {error}")]);
    for secret in [TOKEN, SEC1, PKCS8, SPKI, "edge.example", "alice", "secret", link] {
        assert!(!error.to_string().contains(secret));
    }
}

#[test]
fn basic_preserves_tls_plus_and_once_decoded_path() {
    let input = basic().replace("masque://edge.example:443?", "MASQUE://[2001:db8::1]:8443/?");
    let input = format!("{input}&alpn=h2&sni=tls.example&host=http.example%3A8443&path=%2Fa+b%252F%2F%7Btarget%7D/%7Bipproto%7D/#A+B%20%2520");
    let node = parse_link(&input).unwrap();
    assert_eq!((node.server.as_str(), node.port), ("2001:db8::1", 8443));
    assert_eq!(node.name, "A+B %20");
    assert!(matches!(&node.protocol, Protocol::XrayOutbound { kind, .. } if kind == "masque"));
    assert!(node.udp && links::to_link(&node).is_none());
    assert!(links::without_certificate_authorities(&input).is_none());
    assert_eq!(gen_xray::outbound(&node).unwrap(), json!({
        "protocol": "masque", "tag": "A+B %20", "settings": { "address": "2001:db8::1", "port": 8443 },
        "streamSettings": {
            "network": "masque", "security": "tls",
            "tlsSettings": { "serverName": "tls.example", "alpn": ["h2"] },
            "masqueSettings": {
                "host": "http.example:8443", "path": "/a+b%2F/{target}/{ipproto}/",
                "headers": { "Authorization": format!("Basic {TOKEN}") }
            }
        }
    }));
}

#[test]
fn empty_userinfo_and_inert_fields_keep_secure_defaults() {
    let node = parse_link(&basic()).unwrap();
    let input = basic().replace("://", "://@");
    assert_eq!(parse_link(&format!("{input}&insecure=0&allowInsecure=0&address=&dns=&path=&alpn=h3")).unwrap(), node);
    let out = gen_xray::outbound(&node).unwrap();
    assert_eq!(out["streamSettings"]["tlsSettings"], json!({ "serverName": "edge.example", "alpn": ["h3"] }));
    assert_eq!(out["streamSettings"]["masqueSettings"], json!({ "headers": { "Authorization": format!("Basic {TOKEN}") } }));
    assert!(out["settings"].get("remoteDNS").is_none());
}

#[test]
fn warp_keeps_both_key_formats_addresses_and_remote_dns() {
    for key in [SEC1, PKCS8] {
        for encoded in [escaped(key), key.to_string()] {
            let input = format!("{}%2C2001:db8::1&dns=192.0.2.53%2C2001:db8::53", warp(&encoded));
            let out = gen_xray::outbound(&parse_link(&input).unwrap()).unwrap();
            assert_eq!(out["settings"]["remoteDNS"], json!(["192.0.2.53", "2001:db8::53"]));
            assert_eq!(out["streamSettings"]["masqueSettings"], json!({
                "warp": { "privateKey": key, "publicKey": SPKI, "address": ["192.0.2.1/32", "2001:db8::1"] }
            }));
        }
    }
}

#[test]
fn plain_and_wrapped_lists_round_trip_through_xray_and_local_bridges() {
    let body = format!("{}&alpn=h2#Basic\n{}#Warp", basic(), warp(PKCS8));
    for input in [&body, &STANDARD.encode(&body)] {
        let parsed = subscription::parse(input).unwrap();
        assert_eq!(parsed.format, Format::Links);
        assert!(parsed.warnings.is_empty());
        let nodes = parsed.nodes;
        let plan = compat::plan(&nodes, CorePreference::Auto);
        assert_eq!(plan.bridged, ["Basic", "Warp"]);
        assert!(plan.needs_sidecar() && plan.dropped.is_empty());
        assert!(compat::plan(&nodes, CorePreference::Xray).dropped.is_empty());
        assert_eq!(compat::plan(&nodes, CorePreference::Mihomo).dropped.len(), 2);

        let opts = RuntimeOptions::default();
        let bridges = Bridges::from([("Basic".into(), 11001), ("Warp".into(), 11002)]);
        let yaml = from_nodes(&nodes, &plan, &bridges, &opts);
        assert!(!yaml.contains(TOKEN) && !yaml.contains(PKCS8));
        let front = subscription::parse(&yaml).unwrap();
        let sidecar = gen_xray::sidecar(&[(&nodes[0], 11001), (&nodes[1], 11002)], &opts);
        let back = subscription::parse(&sidecar).unwrap();
        assert_eq!(back.format, Format::Xray);
        assert_eq!(back.nodes.len(), 2);
        for (i, node) in nodes.iter().enumerate() {
            assert_eq!(front.nodes[i].server, "127.0.0.1");
            assert_eq!(front.nodes[i].port, bridges[&node.name]);
            assert!(matches!(front.nodes[i].protocol, Protocol::Socks { .. }));
            assert_eq!(gen_xray::outbound(&back.nodes[i]), gen_xray::outbound(node));
        }
    }
}

#[test]
fn auto_keeps_reserved_sidecar_tags_distinct_from_masque_remarks() {
    let opts = RuntimeOptions { anti_dpi: true, anti_dpi_port: Some(17100), ..Default::default() };
    for (block, dpi) in [("block", "anti-dpi"), ("BlOcK", "Anti-DPI")] {
        let body = format!("{}#{block}\n{}#{dpi}", basic(), warp(PKCS8));
        let nodes = subscription::parse(&body).unwrap().nodes;
        let plan = compat::plan(&nodes, CorePreference::Auto);
        assert_eq!(plan.bridged, [format!("MASQUE ({block})"), format!("MASQUE ({dpi})")]);
        let config = gen_xray::sidecar(&[(&nodes[0], 11001), (&nodes[1], 11002)], &opts);
        let doc: serde_json::Value = serde_json::from_str(&config).unwrap();
        let outbounds = &doc["outbounds"];
        for (i, tag) in plan.bridged.iter().enumerate() {
            assert_eq!(outbounds[i]["tag"], tag.as_str());
            assert_eq!(doc["routing"]["rules"][i]["outboundTag"], tag.as_str());
            assert_eq!(outbounds[i]["streamSettings"]["sockopt"]["dialerProxy"], "anti-dpi");
        }
        assert_eq!(outbounds[2]["tag"], "anti-dpi");
        assert_eq!(outbounds[3]["tag"], "block");
    }
}

#[test]
fn mixed_bridges_cannot_shadow_sidecar_outbounds() {
    let mut body = format!("{}#Edge", basic());
    for name in ["block", "anti-dpi", "node:block", "node:anti-dpi"] {
        body.push_str(&format!("\nvless://u@h:443?type=xhttp#{name}"));
    }
    let nodes = subscription::parse(&body).unwrap().nodes;
    let plan = compat::plan(&nodes, CorePreference::Auto);
    assert_eq!(plan.bridged, ["Edge", "block", "anti-dpi", "node:block", "node:anti-dpi"]);
    let bridges: Vec<_> = nodes.iter().zip(11001u16..).collect();
    for anti_dpi in [false, true] {
        let opts = RuntimeOptions { anti_dpi, anti_dpi_port: anti_dpi.then_some(17100), ..Default::default() };
        let doc: serde_json::Value = serde_json::from_str(&gen_xray::sidecar(&bridges, &opts)).unwrap();
        let outbounds = doc["outbounds"].as_array().unwrap();
        let tags: std::collections::HashSet<_> = outbounds.iter().map(|o| o["tag"].as_str().unwrap()).collect();
        assert_eq!(tags.len(), outbounds.len());
        assert!(tags.contains("block"));
        assert_eq!(tags.contains("anti-dpi"), anti_dpi);
        for (i, name) in plan.bridged.iter().enumerate() {
            let rule = &doc["routing"]["rules"][i];
            assert_eq!(rule["inboundTag"][0], doc["inbounds"][i]["tag"]);
            assert_eq!(rule["outboundTag"], outbounds[i]["tag"]);
            assert_eq!(outbounds[i]["tag"], gen_xray::node_tag(name));
        }
    }
}

#[test]
fn clash_masque_remains_native() {
    let proxy = json!({ "type": "masque", "name": "Native", "server": "edge.example", "port": 443, "private-key": SEC1, "public-key": SPKI });
    let node = clash::from_clash(&proxy).unwrap();
    assert!(compat::supports(CoreKind::Mihomo, &node));
    assert!(!compat::supports(CoreKind::Xray, &node));
    assert_eq!(clash::to_clash(&node), proxy);
}

#[test]
fn only_one_basic_header_with_complete_credentials() {
    let link = |text: &str| format!("masque://{ENDPOINT}&headers={}", escaped(text));
    for text in [
        "", "{}", "null", r#"["Basic dTpw"]"#, r#"{"Authorization":42}"#,
        r#"{"Authorization":"Basic dTpw","Authorization":"Basic dTpw"}"#,
        r#"{"Authorization":"Basic dTpw","\u0041uthorization":"Basic dTpw"}"#,
        r#"{"Authorization":"Basic dTpw","Host":"secret"}"#,
        r#"{"Authorization":"Bearer secret"}"#, r#"{"Authorization":"Basic !!!"}"#,
        r#"{"Authorization":"Basic dTpw\r\nInjected: secret"}"#,
    ] {
        rejected(&link(text));
    }
    for pair in ["", "alice", "alice:", ":secret", " :secret", "a b:secret", "@example.test:secret", "alice@:secret", "alice:  ", "alice:\nsecret"] {
        let auth = format!("Basic {}", STANDARD.encode(pair));
        rejected(&link(&json!({ "Authorization": auth }).to_string()));
    }
    assert!(parse_link(&link(r#"{"Authorization":"Basic dTpw"}"#)).is_ok());
}

#[test]
fn no_missing_or_mixed_authentication() {
    rejected(&format!("masque://{ENDPOINT}"));
    rejected(&format!("masque://{SEC1}@{ENDPOINT}&address=192.0.2.1"));
    rejected(&format!("masque://{SEC1}@{ENDPOINT}&publickey={SPKI}"));
    rejected(&warp(""));
    rejected(&basic().replace("://", &format!("://{SEC1}@")));
    rejected(&format!("{}&publickey={SPKI}", basic()));
    rejected(&format!("{}&address=192.0.2.1", basic()));
    rejected(&format!("{}&headers=", warp(SEC1)));
}

#[test]
fn rejects_wrong_key_types_lengths_curves_and_malformed_points() {
    let corrupt = |key: &str, at: usize| {
        let mut der = STANDARD.decode(key).unwrap();
        der[at] ^= 1;
        STANDARD.encode(der)
    };
    for key in [
        SPKI.into(), "AAAA".repeat(60), STANDARD.encode([1; 32]), corrupt(SEC1, 1),
        corrupt(SEC1, 50), corrupt(PKCS8, 26), corrupt(PKCS8, 28), corrupt(PKCS8, 73),
        PKCS8.replace('+', "-"), format!("{SEC1}="),
    ] {
        rejected(&warp(&key));
    }
    for key in [SEC1.into(), corrupt(SPKI, 1), corrupt(SPKI, 22), corrupt(SPKI, 26), STANDARD.encode([1; 65])] {
        rejected(&warp(SEC1).replace(SPKI, &key));
    }
}

#[test]
fn invalid_warp_keys_do_not_break_other_masque_links() {
    let order = *b"\xff\xff\xff\xff\x00\x00\x00\x00\xff\xff\xff\xff\xff\xff\xff\xff\xbc\xe6\xfa\xad\xa7\x17\x9e\x84\xf3\xb9\xca\xc2\xfc\x63\x25\x51";
    for scalar in [[0; 32], order, [0xff; 32]] {
        let mut der = STANDARD.decode(SEC1).unwrap();
        der[7..39].copy_from_slice(&scalar);
        rejected(&warp(&STANDARD.encode(der)));
    }

    let off_curve = |key: &str| {
        let mut der = STANDARD.decode(key).unwrap();
        *der.last_mut().unwrap() ^= 1; // Change only the last byte of Y.
        STANDARD.encode(der)
    };
    rejected(&warp(&off_curve(PKCS8)));
    let invalid = warp(SEC1).replace(SPKI, &off_curve(SPKI));
    rejected(&invalid);
    let body = format!("{}#Basic\n{invalid}\n{}#Warp", basic(), warp(SEC1));
    let parsed = subscription::parse(&body).unwrap();
    assert_eq!(parsed.warnings.len(), 1);
    assert_eq!(compat::plan(&parsed.nodes, CorePreference::Auto).bridged, ["Basic", "Warp"]);
}

#[test]
fn rejects_bad_prefixes_and_repeated_address_families() {
    for csv in [
        "", "edge.example", "192.0.2.1/", "192.0.2.1/+1", "192.0.2.1/032", "192.0.2.1/33",
        "2001:db8::1/064", "2001:db8::1/129", "::1,", "::1,::2", "192.0.2.1,192.0.2.2/32",
    ] {
        rejected(&warp(SEC1).replace("192.0.2.1/32", csv));
    }
}

#[test]
fn rejects_invalid_endpoints_queries_and_paths_without_echoing_input() {
    for endpoint in ["edge.example", "edge.example:0", "edge.example:65536", "bad_host:443", "::1:443", "edge.example:443/a", "a@b@c:443"] {
        rejected(&basic().replace("edge.example:443", endpoint));
    }
    rejected(&basic().replace("security=tls", "security=none"));
    rejected(&basic().replace("type=masque", "type=ws"));
    for suffix in [
        "&", "&secret", "&secret=alice", "&insecure=1", "&allowInsecure=true", "&fp=chrome", "&alpn=h2,h3", "&alpn=http/1.1",
        "&headers=", "&alpn=h2&%61lpn=h2", "&security=tls", "&sni=a:443", "&host=a%0D%0Asecret", "&host=alice@edge.example",
        "&dns=192.0.2.1/32", "&dns=::1,,::2", "&dns=example.test", "&path=relative", "&path=//secret", "&path=/%GG",
        "&path=/%25", "&path=/%252", "&path=/%25GG", "&path=/%7Bsecret%7D", "&path=/{target", "&path=/ipproto}",
        "&path=/{{target}}", "&path=/%5Csecret", "#%FF", "#secret%0A",
    ] {
        rejected(&format!("{}{suffix}", basic()));
    }
}

#[test]
fn link_and_shared_limits_skip_only_the_overflow() {
    rejected(&format!("{}#{}", basic(), "x".repeat(super::MAX_LINK_BYTES)));
    let input = format!("{}#{}\n", basic(), "x".repeat(12000));
    let body = format!("{}trojan://pw@other.example:443#ok", input.repeat(200));
    let parsed = subscription::parse(&body).unwrap();
    assert!(parsed.nodes.len() > 1 && parsed.nodes.len() < 201);
    assert_eq!(parsed.nodes.last().unwrap().name, "ok");
    assert!(parsed.warnings[0].contains("too much data across MASQUE links"));
    assert!(!parsed.warnings.join("").contains(TOKEN));
}

use base64::{Engine as _, engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD}};
use proptest::prelude::*;
use serde_json::json;

use super::MAX_ADDRESSES;
use crate::gen_mihomo::{Bridges, from_nodes, merge_clash, sanitize_for_service};
use crate::links::{parse_link, to_link};
use crate::model::Protocol;
use crate::subscription::{self, Format, ParseError};
use crate::{CorePreference, RuntimeOptions, clash, compat};

const STATIC: &[u8] = b"\x01\x0bvpn.example\x02\x0d192.0.2.1:443\x05\x05alice\x06\x06SeCrEt";
const URL: &[u8] = b"https://private:token@refresh.example:8443/path?key=hidden";

fn link(bytes: &[u8]) -> String {
    format!("tt://?{}", URL_SAFE_NO_PAD.encode(bytes))
}

fn with_fields(fields: &[(u8, &[u8])]) -> String {
    let mut bytes = STATIC.to_vec();
    for &(tag, value) in fields {
        bytes.push(tag);
        let len = value.len();
        if len < 64 {
            bytes.push(len as u8);
        } else {
            assert!(len < 16384);
            bytes.extend_from_slice(&(0x4000 | len as u16).to_be_bytes());
        }
        bytes.extend_from_slice(value);
    }
    link(&bytes)
}

fn rejected(input: &str) {
    let error = subscription::parse(input).unwrap_err();
    assert!(matches!(error, ParseError::ShareLink { scheme: "TrustTunnel", .. }));
    let message = error.to_string();
    for secret in ["alice", "SeCrEt", "private", "token", "refresh.example", "hidden", input] {
        assert!(!message.contains(secret));
    }
}

#[test]
fn basic_auth_rejects_colons_only_in_the_final_username() {
    rejected(&with_fields(&[(5, b"private:token")]));

    let input = with_fields(&[(5, b"private:token"), (5, b"bob"), (6, b":one:two:")]);
    let proxy = clash::to_clash(&parse_link(&input).unwrap());
    assert_eq!(proxy["username"], "bob");
    assert_eq!(proxy["password"], ":one:two:");
}

#[test]
fn only_the_final_version_controls_support_but_each_encoding_must_be_valid() {
    assert_eq!(parse_link(&with_fields(&[(0, &[3]), (0, &[1])])).unwrap(), parse_link(&link(STATIC)).unwrap());
    rejected(&with_fields(&[(0, &[1]), (0, &[3])]));
    rejected(&with_fields(&[(0, &[0x40]), (0, &[1])]));
    rejected(&with_fields(&[(0, &[1, 0]), (0, &[1])]));
}

#[test]
fn defaults_versions_scheme_and_import_only() {
    let expected = json!({
        "name": "vpn.example", "type": "trusttunnel", "server": "192.0.2.1", "port": 443,
        "username": "alice", "password": "SeCrEt", "sni": "vpn.example",
        "client-fingerprint": "chrome", "quic": false, "udp": true
    });
    for input in [
        link(STATIC).replacen("tt:", "TT:", 1),
        with_fields(&[(0, &[0]), (4, &[1]), (7, &[0]), (9, &[1]), (10, &[0]), (16, &[0])]),
        with_fields(&[(0, &[1])]),
        with_fields(&[(7, &[1]), (7, &[0]), (10, &[1]), (10, &[0]), (16, &[1]), (16, &[0])]),
        with_fields(&[(0, &[2])]),
    ] {
        let node = parse_link(&input).unwrap();
        assert_eq!(node.transport_label(), "HTTP/2");
        assert!(matches!(&node.protocol, Protocol::Other { kind, raw } if kind == "trusttunnel" && *raw == expected));
        assert!(to_link(&node).is_none());
        assert!(crate::links::without_certificate_authorities(&input).is_none());
    }
}

#[test]
fn ordered_addresses_and_last_singletons_in_plain_and_wrapped_lists() {
    let input = with_fields(&[
        (3, b"old.example"), (9, &[1]), (2, b"[2001:db8::1]:8443"), (4, &[0]),
        (1, b"identity.example"), (5, b"test+user"), (6, b" a:b/% "), (12, b"Old"),
        (3, b"cover.example"), (9, &[2]), (2, b"edge.example:1"), (12, b"Office"),
        (13, b"\x071.1.1.1\x0810.0.0.1"), (0, &[2]), (16, &[0]),
    ]);
    assert!(parse_link(&input).unwrap_err().to_string().contains("multiple addresses"));
    for body in [&input, &STANDARD.encode(&input)] {
        let parsed = subscription::parse(body).unwrap();
        assert_eq!(parsed.format, Format::Links);
        assert!(parsed.warnings.is_empty());
        assert_eq!(parsed.nodes.len(), 3);
        for (node, (server, port)) in parsed.nodes.iter().zip([("192.0.2.1", 443), ("2001:db8::1", 8443), ("edge.example", 1)]) {
            assert_eq!((node.server.as_str(), node.port), (server, port));
            assert_eq!(node.transport_label(), "HTTP/3");
            assert!(node.udp);
            assert_eq!(node.name, format!("Office ({}:{port})", crate::links::host_for_uri(server)));
            assert_eq!(clash::to_clash(node), json!({
                "name": node.name, "type": "trusttunnel", "server": server, "port": port,
                "username": "test+user", "password": " a:b/% ", "sni": "cover.example",
                "name-cert-verify": "identity.example", "quic": true, "udp": true
            }));
        }
    }
}

#[test]
fn native_generated_and_service_configs_keep_the_static_proxy_only() {
    for protocol in [1, 2] {
        let input = with_fields(&[(3, b"cover.example"), (9, &[protocol]), (12, b"country:DE"), (14, URL)]);
        let node = parse_link(&input).unwrap();
        assert!(crate::gen_mihomo::rule_server_name(&node.name));
        let expected = clash::to_clash(&node);
        assert_eq!(expected["name-cert-verify"], "vpn.example");
        assert_eq!(expected["sni"], "cover.example");
        assert_eq!(expected.get("client-fingerprint").is_some(), protocol == 1);
        let nodes = [node];
        let opts = RuntimeOptions { secret: "0123456789abcdef0123".into(), ..Default::default() };
        let generated = from_nodes(&nodes, &compat::plan(&nodes, CorePreference::Auto), &Bridges::new(), &opts);
        let native = format!("proxies:\n  - {expected}\n");
        let merged = merge_clash(&native, &opts).unwrap();
        for yaml in [&native, &generated, &merged, &sanitize_for_service(&generated).unwrap(), &sanitize_for_service(&merged).unwrap()] {
            assert!(!yaml.contains("refresh.example") && !yaml.contains("private:token") && !yaml.contains("hidden"));
            let parsed = subscription::parse(yaml).unwrap();
            assert_eq!(parsed.format, Format::Clash);
            assert_eq!(parsed.nodes, nodes);
            assert_eq!(clash::to_clash(&parsed.nodes[0]), expected);
        }
    }
}

#[test]
fn one_private_snapshot_warning_per_line_including_overflow() {
    let input = with_fields(&[(14, URL), (2, b"another.example:443"), (14, URL)]);
    for version in [0, 1, 2] {
        let parsed = subscription::parse(&with_fields(&[(0, &[version]), (14, URL)])).unwrap();
        assert_eq!(parsed.nodes.len(), 1);
        assert_eq!(parsed.warnings, ["Line 1: Imported static TrustTunnel settings only. The subscription will not refresh."]);
    }
    let bad = with_fields(&[(7, &[0]), (14, URL), (7, &[1])]);
    let body = format!("# header\n{input}\n{}", format!("{bad}\n").repeat(21));
    let parsed = subscription::parse(&body).unwrap();
    assert_eq!(parsed.nodes.len(), 2);
    assert_eq!(parsed.warnings.len(), 20);
    assert!(parsed.warnings[0].starts_with("Line 2: Imported static TrustTunnel"));
    assert!(parsed.warnings[1].starts_with("Line 3: invalid TrustTunnel link"));
    assert!(parsed.warnings.iter().all(|w| !w.contains(&bad) && !w.contains("private") && !w.contains("SeCrEt")));
    assert_eq!(parsed.warnings[19], "+3 more warnings");
    let parsed = subscription::parse(&format!("{input}\n").repeat(23)).unwrap();
    assert_eq!(parsed.nodes.len(), 46);
    assert_eq!(parsed.warnings[19], "+4 more warnings");
    let report = format!("{parsed:?}");
    for secret in ["refresh.example", "token", "hidden", "private", &input] {
        assert!(!report.contains(secret));
    }
}

#[test]
fn rejects_partial_invalid_and_unsupported_fields_atomically() {
    for bad in ["tt://?", "tt://private", "tt://?+/", "tt://?_x", "tt://?AA==", "tt://?AA#private", "tt://?AA%20"] {
        rejected(bad);
    }
    rejected(&format!("tt://?{}", "A".repeat(super::MAX_LINK_BYTES + 1)));
    let subscription = b"\x00\x01\x02\x0e\x0fhttps://private";
    rejected(&link(subscription));
    // Missing address, with and without a subscription URL.
    let partial = b"\x05\x01u\x06\x01p\x01\x03vpn";
    rejected(&link(partial));
    rejected(&link(&[&subscription[..], &partial[..]].concat()));
    let invalid: &[(u8, &[u8])] = &[
        (0, b""), (0, &[3]), (0, &[1, 0]), (0, &[0x40]), (1, b""), (1, b"bad:443"),
        (1, b"one|two"), (1, b"a..b"), (3, b""), (3, b"bad sni"), (4, &[2]), (4, &[0, 1]),
        (5, b""), (6, b""), (5, &[0xff]), (6, b"pw\0"), (7, &[1]), (7, &[2]), (7, &[]),
        (8, &[]), (8, &[0x30, 0]), (9, &[0]), (9, &[3]), (9, &[1, 2]), (10, &[1]), (10, &[7]),
        (11, b"ff/ff"), (11, b""), (12, b"a\nb"), (13, &[2, 1]), (13, &[1, 255]), (13, &[0xc0]),
        (14, b"http://private:token@refresh.example"), (14, b"https:///private"), (14, b"https://a:0"),
        (14, b"https://"), (14, b"https://a/%gg"), (14, b"https://a b"), (15, b"abcd"), (15, b""),
        (16, &[1]), (16, &[7]), (16, b"chrome"), (16, &[0, 0]),
    ];
    for &field in invalid {
        rejected(&with_fields(&[(14, URL), field, (63, b"unknown")]));
    }
    for bad in ["", "h", "h:", "h:+1", "h:0", "h:65536", "h:000001", "127.0.0.999:1", "user@host:1", "h/x:2", "::1:443", "[h]:1", "[::1]x:1"] {
        rejected(&with_fields(&[(2, bad.as_bytes())]));
    }
}

#[test]
fn every_varint_width_checked_without_tag_or_length_truncation() {
    let mut data = STATIC.to_vec();
    // Four-byte tag 9 and two-byte length, then an eight-byte unknown tag
    // whose low 32 bits spell tag 7. Its payload is opaque.
    data.extend_from_slice(&[0x80, 0, 0, 9, 0x40, 1, 2, 0xc0, 0, 0, 1, 0, 0, 0, 7, 1, 1]);
    data.extend_from_slice(&[0, 8, 0xc0, 0, 0, 0, 0, 0, 0, 2]);
    assert_eq!(parse_link(&link(&data)).unwrap().transport_label(), "HTTP/3");
    let malformed: &[&[u8]] = &[
        &[0x40], &[0x80, 0, 0], &[0xc0], &[17], &[17, 0x40], &[17, 2, 1],
        &[17, 0xc0, 0, 0, 1, 0, 0, 0, 0], &[17, 255, 255, 255, 255, 255, 255, 255, 255],
        &[0x40, 7, 1, 1], &[0xc0, 0, 0, 0, 0, 0, 0, 15, 0],
    ];
    for &tail in malformed {
        rejected(&link(&[STATIC, tail].concat()));
    }
}

#[test]
fn budgets_limit_repeated_data_before_expanding_a_line() {
    let mut fields: Vec<(u8, &[u8])> = vec![(2, b"h:1"); MAX_ADDRESSES - 1];
    let full = with_fields(&fields);
    assert_eq!(subscription::parse(&full).unwrap().nodes.len(), MAX_ADDRESSES);
    fields.push((2, b"h:1"));
    rejected(&with_fields(&fields));
    fields.pop();
    let password = vec![b'x'; 2000];
    fields.push((6, &password));
    rejected(&with_fields(&fields));

    let parsed = subscription::parse(&format!("{full}\n").repeat(65)).unwrap();
    assert!(!parsed.warnings.is_empty());
    assert!(parsed.nodes.len() < 64 * MAX_ADDRESSES);
    assert_eq!(parsed.nodes.len() % MAX_ADDRESSES, 0);
}

proptest! {
    #[test]
    fn unknown_fields_are_opaque_and_preserve_credentials(
        tag in 17u8..64, extra in prop::collection::vec(any::<u8>(), 0..300),
        password in "[a-zA-Z0-9+:/@% ]{1,100}", quic in any::<bool>(),
    ) {
        let input = with_fields(&[(tag, &extra), (6, password.as_bytes()), (9, &[if quic { 2 } else { 1 }])]);
        let node = parse_link(&input).unwrap();
        let proxy = clash::to_clash(&node);
        prop_assert_eq!(proxy["password"].as_str(), Some(password.as_str()));
        prop_assert_eq!(proxy["quic"].as_bool(), Some(quic));
        prop_assert_eq!(clash::from_clash(&proxy).unwrap(), node);
    }

    #[test]
    fn arbitrary_tlv_suffix_never_panics_or_enables_insecure_options(tail in prop::collection::vec(any::<u8>(), 0..512)) {
        let input = link(&[STATIC, &tail].concat());
        if let Ok(parsed) = subscription::parse(&input) {
            for node in parsed.nodes {
                let proxy = clash::to_clash(&node);
                prop_assert!(proxy.get("skip-cert-verify").is_none());
                prop_assert!(proxy.get("certificate").is_none());
                prop_assert!(proxy.get("dialer-proxy").is_none());
            }
        }
    }
}

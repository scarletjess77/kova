//! Property tests for what Kova reads from strangers: subscriptions, share links and
//! whole profiles. Two things must hold for any input: nothing panics (a release build
//! aborts on a panic), and a config made from a profile never gets the keys or the
//! listeners Kova keeps for itself (see `common/invariants.rs`).
//!
//! `PROPTEST_CASES` raises the number of cases for a longer local run.

#[path = "common/invariants.rs"]
mod invariants;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use kova_core::compat::{CorePreference, plan};
use kova_core::gen_mihomo::{self, Bridges, merge_clash, sanitize_for_service};
use kova_core::gen_xray::{self, Selection};
use kova_core::options::{Preset, RuntimeOptions};
use kova_core::{Node, clash, gen_shoes, links, singbox, subscription, xray_json};
use proptest::prelude::*;
use proptest::sample::{select, subsequence};
use proptest::strategy::ValueTree;
use proptest::test_runner::{FileFailurePersistence, TestRunner};
use serde_json::{Value, json};

const SECRET: &str = "0123456789abcdef0123456789abcdef";

fn config() -> ProptestConfig {
    ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct("tests/properties.proptest-regressions"))),
        ..ProptestConfig::default()
    }
}

// ------------------------------------------------------------------ profiles

/// The ways a document can write a key.
#[derive(Debug, Clone, Copy)]
enum Spelling {
    Plain,
    Single,
    Double,
    Escaped(usize),
    StrTag,
    VerbatimTag,
    CustomTag,
    Upper,
    Underscore,
    LookAlike,
}

/// Mostly spellings that read as the key itself, so most documents are accepted.
fn spelling() -> impl Strategy<Value = Spelling> {
    prop_oneof![
        12 => Just(Spelling::Plain),
        2 => Just(Spelling::Single),
        2 => Just(Spelling::Double),
        2 => (0usize..32).prop_map(Spelling::Escaped),
        1 => Just(Spelling::StrTag),
        1 => Just(Spelling::VerbatimTag),
        1 => Just(Spelling::CustomTag),
        2 => Just(Spelling::Upper),
        2 => Just(Spelling::Underscore),
        1 => Just(Spelling::LookAlike),
    ]
}

fn write_key(name: &str, how: Spelling) -> String {
    match how {
        Spelling::Plain => name.into(),
        Spelling::Single => format!("'{name}'"),
        Spelling::Double => format!("\"{name}\""),
        Spelling::Escaped(at) => {
            let at = at % name.len();
            format!("\"{}\\x{:02x}{}\"", &name[..at], name.as_bytes()[at], &name[at + 1..])
        }
        Spelling::StrTag => format!("!!str {name}"),
        Spelling::VerbatimTag => format!("!<str> {name}"),
        Spelling::CustomTag => format!("!x {name}"),
        Spelling::Upper => name.to_ascii_uppercase(),
        Spelling::Underscore => name.replace('-', "_"),
        Spelling::LookAlike => name.replace('s', "\u{17f}").replace('k', "\u{212a}"),
    }
}

fn key(name: &'static str) -> impl Strategy<Value = String> {
    spelling().prop_map(move |how| write_key(name, how))
}

fn text(options: &'static [&'static str]) -> impl Strategy<Value = String> {
    select(options).prop_map(|s| s.to_string())
}

/// `{k: v, ...}` from the fields that are there.
fn flow_map(fields: Vec<Option<(String, String)>>) -> String {
    let fields: Vec<String> = fields.into_iter().flatten().map(|(k, v)| format!("{k}: {v}")).collect();
    format!("{{{}}}", fields.join(", "))
}

fn field(name: &'static str, values: &'static [&'static str]) -> impl Strategy<Value = Option<(String, String)>> {
    proptest::option::weighted(0.6, (key(name), text(values)))
}

const ADDRESSES: &[&str] = &["'0.0.0.0'", "'::'", "'192.168.1.2'", "127.0.0.1", "'::1'", "localhost", "''", "0", "null", "[0.0.0.0]"];

fn listener() -> impl Strategy<Value = String> {
    (
        (key("name"), 0u8..9).prop_map(|(k, n)| Some((k, format!("l{n}")))),
        field("type", &["mixed", "tunnel", "TUNNEL", "tun", "Tun", "vmess", "VLESS", "socks", "http", "hysteria2"]),
        field("port", &["7000", "'7001'"]),
        field("listen", ADDRESSES),
        // A second spelling of the address, for a decoder that takes the other one.
        proptest::option::weighted(0.05, text(ADDRESSES).prop_map(|v| ("Listen".to_string(), v))),
        field("users", &["[]", "[{username: '', password: ''}]", "[{username: a, password: b}]", "['']", "{a: b}"]),
        field("masquerade", &["'https://a.example'", "'HTTP://b.example'", "'file:///C:/'", "/etc", "{type: file, dir: /}", "7"]),
    )
        .prop_map(|(a, b, c, d, e, f, g)| flow_map(vec![a, b, c, d, e, f, g]))
}

fn tunnel() -> impl Strategy<Value = String> {
    prop_oneof![
        text(&[
            "'tcp,0.0.0.0:6553,1.1.1.1:53,DIRECT'", "'tcp/udp,[::]:53,a.example:1'", "'udp,6553,a.example:1'", "'tcp,[::1]:80,a:1'",
            "'tcp, :53 ,a:1'", "'tcp'", "''", "'tcp,host.example:99999,a:1'",
        ]),
        (field("address", &["'0.0.0.0:6553'", "'[::]:53'", "'6553'", "'127.0.0.1:1'", "nonsense", "7"]), field("target", &["'a.example:80'"]))
            .prop_map(|(a, b)| flow_map(vec![a, b])),
    ]
}

fn providers() -> impl Strategy<Value = String> {
    let provider = (
        field("type", &["http", "file", "inline", "HTTP", "File", "other", "[file]"]),
        field("url", &["'https://e.example/s'", "'http://127.0.0.1:1234/t/kova-learned-direct.txt'", "'file:///C:/'"]),
        field(
            "path",
            &[
                "./GeoSite.dat", "'./x/../Config.YAML'", "'C:\\x\\geoip.dat'", "'geoip.dat. '", "'a.txt:stream'", "'GEOSIT~1.DAT'",
                "''", "./ok.yaml", "./kova-learned-direct.txt", "7",
            ],
        ),
    )
        .prop_map(|(a, b, c)| flow_map(vec![a, b, c]));
    proptest::collection::vec((text(&["p", "q", "kova-learned-direct", "1"]), provider), 0..3)
        .prop_map(|mut entries| {
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            entries.dedup_by(|a, b| a.0 == b.0);
            flow_map(entries.into_iter().map(Some).collect())
        })
}

fn list_of(item: impl Strategy<Value = String>) -> impl Strategy<Value = String> {
    proptest::collection::vec(item, 0..3).prop_map(|v| format!("[{}]", v.join(", ")))
}

/// Keys worth putting in a profile: what Kova strips or confines, and what it sets itself.
fn top_key() -> impl Strategy<Value = &'static str> {
    prop_oneof![
        4 => select(invariants::STRIPPED),
        1 => select(invariants::SERVICE_STRIPPED),
        6 => select(&["listeners", "tunnels", "dns", "proxy-providers", "rule-providers", "ntp", "tls"][..]),
        2 => select(&["secret", "external-controller", "allow-lan", "bind-address", "geo-auto-update", "tun", "mixed-port", "proxies"][..]),
    ]
}

fn value_for(name: &'static str) -> BoxedStrategy<String> {
    match name {
        "listeners" => list_of(listener()).boxed(),
        "tunnels" => list_of(tunnel()).boxed(),
        "proxy-providers" | "rule-providers" => providers().boxed(),
        "dns" => (field("listen", &["'0.0.0.0:53'", "':53'", "'[::]:1053'", "'127.0.0.1:53'", "'53'"]), field("enable", &["true"]))
            .prop_map(|(a, b)| flow_map(vec![a, b]))
            .boxed(),
        "ntp" => (field("write-to-system", &["true"]), field("enable", &["true"])).prop_map(|(a, b)| flow_map(vec![a, b])).boxed(),
        "tun" => text(&["{enable: true}", "true"]).boxed(),
        "tls" => text(&["{custom-certifactes: [x]}", "{custom-certificates: [x], certificate: c.pem}", "{<<: {custom-certifactes: [x]}}"]).boxed(),
        "proxies" => text(&[
            "[{name: A, type: trojan, server: a.example, port: 443, password: x}]",
            "[{name: RU-1, type: vless, server: b, port: 1, uuid: u, reality-opts: {public-key: k}}]",
            "[7, x, {}]",
        ])
        .boxed(),
        _ => text(&["7000", "'0.0.0.0:9090'", "true", "C:/", "[a]", "{a: b}", "''", "null"]).boxed(),
    }
}

/// How an entry gets into the top level of the document.
#[derive(Debug, Clone, Copy)]
enum Via {
    Direct,
    /// `? key` / `: value`
    Complex,
    Merged,
    /// Merged into a mapping that is itself merged.
    MergedTwice,
}

fn entry() -> impl Strategy<Value = (&'static str, Spelling, String, Via)> {
    let via = prop_oneof![5 => Just(Via::Direct), 1 => Just(Via::Complex), 3 => Just(Via::Merged), 1 => Just(Via::MergedTwice)];
    top_key().prop_flat_map(move |name| (Just(name), spelling(), value_for(name), via.clone()))
}

/// A Clash profile made of such entries, in front of one the service would take.
fn profile() -> impl Strategy<Value = String> {
    let merge_key = prop_oneof![10 => Just("<<"), 1 => Just("\"<<\""), 1 => Just("'<<'"), 1 => Just("!!merge <<"), 1 => Just("!x <<")];
    (any::<bool>(), proptest::collection::vec(entry(), 0..6), merge_key).prop_map(|(head, entries, merge_key)| {
        let mut doc = String::new();
        if head {
            doc.push_str("proxy-groups: [{name: Sel, type: select, proxies: [DIRECT]}]\nrules: ['MATCH,Sel']\n");
        }
        let mut seen = Vec::new();
        let mut merged = Vec::new();
        for (i, (name, how, value, via)) in entries.into_iter().enumerate() {
            // A key given twice outright is a YAML error, which tests nothing.
            if seen.contains(&name) {
                continue;
            }
            seen.push(name);
            let k = write_key(name, how);
            match via {
                Via::Direct => doc.push_str(&format!("{k}: {value}\n")),
                Via::Complex => doc.push_str(&format!("? {k}\n: {value}\n")),
                Via::Merged => {
                    doc.push_str(&format!("x-a{i}: &a{i} {{{k}: {value}}}\n"));
                    merged.push(format!("*a{i}"));
                }
                Via::MergedTwice => {
                    doc.push_str(&format!("x-b{i}: &b{i} {{{k}: {value}}}\nx-a{i}: &a{i} {{<<: *b{i}}}\n"));
                    merged.push(format!("*a{i}"));
                }
            }
        }
        if !merged.is_empty() {
            doc.push_str(&format!("{merge_key}: [{}]\n", merged.join(", ")));
        }
        // After the entries, so a profile's own value for these wins when it gave one.
        for (k, v) in [("external-controller", "127.0.0.1:19097"), ("secret", SECRET)] {
            if !seen.contains(&k) {
                doc.push_str(&format!("{k}: {v}\n"));
            }
        }
        doc
    })
}

fn options() -> impl Strategy<Value = RuntimeOptions> {
    (
        any::<bool>(),
        any::<bool>(),
        subsequence(vec![Preset::BlockAds, Preset::DirectRu, Preset::DirectCn, Preset::ProxyBlockedRu], 0..=4),
        any::<bool>(),
        any::<bool>(),
        proptest::option::of(Just(17100u16)),
    )
        .prop_map(|(allow_lan, apply_rules, presets, without_geodata, hide, anti_dpi_port)| RuntimeOptions {
            secret: SECRET.into(),
            local_password: "local".into(),
            allow_lan,
            apply_rules_to_clash_profiles: apply_rules,
            presets,
            without_geodata,
            hidden_countries: if hide { vec!["RU".into()] } else { Vec::new() },
            hidden_protocols: if hide { vec!["VLESS".into()] } else { Vec::new() },
            anti_dpi: anti_dpi_port.is_some(),
            anti_dpi_port,
            ..Default::default()
        })
}

/// Everything that reads a whole profile, checked where it promises something.
fn read_profile(raw: &str, opts: &RuntimeOptions) {
    if let Ok(out) = merge_clash(raw, opts) {
        invariants::merged(&out, opts.allow_lan, opts.controller_port, &opts.secret);
        // What the app makes, the service takes.
        let service = sanitize_for_service(&out).unwrap_or_else(|e| panic!("the service refused Kova's own config: {e}\n{out}"));
        invariants::for_service(&service);
    }
    if let Ok(out) = sanitize_for_service(raw) {
        invariants::for_service(&out);
    }
    let names = vec!["p".to_string(), "q".to_string()];
    let _ = gen_mihomo::localize_providers_closed(raw, &names, &names[..1]);
    let _ = gen_mihomo::sanitize_provider_for_service(raw);
    let _ = gen_mihomo::http_providers(raw);
    let _ = gen_mihomo::http_rule_providers(raw);
    let _ = gen_mihomo::direct_only(raw);
    let _ = gen_mihomo::global_ua(raw);
    let _ = gen_mihomo::main_group_of(raw);
    let _ = clash::groups(raw);
    let changed = format!("{raw}\nrules: ['MATCH,DIRECT']\n");
    let _ = gen_mihomo::only_routing_differs(raw, &changed, true);
    let _ = gen_mihomo::unchanged_servers(raw, &[], &changed, &[]);
    let _ = gen_mihomo::changed_groups(raw, &changed);
    let _ = gen_mihomo::rule_changes(raw, &changed);
}

/// The generated documents must mostly be ones Kova accepts, or the properties above
/// would hold only because nothing was ever made.
#[test]
fn generated_profiles_are_mostly_accepted() {
    let mut runner = TestRunner::deterministic();
    let strategy = profile();
    let opts = RuntimeOptions { secret: SECRET.into(), ..Default::default() };
    let (mut merged, mut service) = (0, 0);
    for _ in 0..400 {
        let raw = strategy.new_tree(&mut runner).expect("a profile").current();
        merged += usize::from(merge_clash(&raw, &opts).is_ok());
        service += usize::from(sanitize_for_service(&raw).is_ok());
    }
    assert!(merged >= 100, "only {merged} of 400 profiles were merged");
    assert!(service >= 80, "only {service} of 400 profiles went to the service");
}

// ------------------------------------------------------------------ links and subscriptions

/// Text with the punctuation the parsers split on.
fn junk() -> impl Strategy<Value = String> {
    "[a-zA-Z0-9%+/=:@?&#\\[\\]._~;,!*'(){}<>| \\\\\"\u{e9}\u{417}\u{1f1f7}\u{1f1fa}-]{0,24}"
}

const SCHEMES: &[&str] =
    &["vless", "VMess", "trojan", "ss", "hysteria2", "hy2", "tuic", "wireguard", "wg", "anytls", "socks", "socks5", "naive+https", "naive", "http", "kova"];

const PARAMS: &[&str] = &[
    "type", "security", "path", "host", "sni", "alpn", "fp", "pbk", "sid", "flow", "encryption", "serviceName", "mode", "extra", "ech",
    "pcs", "allowInsecure", "plugin", "obfs", "obfs-password", "mport", "upmbps", "congestion_control", "publickey", "address",
    "reserved", "mtu", "padding", "privatekey",
];

fn link() -> impl Strategy<Value = String> {
    let host = prop_oneof![text(&["a.example", "[2001:db8::1]", "[", "]", "203.0.113.1", ""]), junk()];
    let port = prop_oneof![text(&["443", "0", "65536", "443,20000-30000", "-1", ""]), junk()];
    let value = prop_oneof![
        text(&["ws", "grpc", "xhttp", "tls", "reality", "1", "{\"a\":1}", "obfs-local;obfs=tls;obfs-host=a", "v2ray-plugin;tls", "\\;\\=", "1,2,3", "AAAA"]),
        junk(),
    ];
    let params = proptest::collection::vec((select(PARAMS), value), 0..6)
        .prop_map(|p| p.into_iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"));
    let uri = (select(SCHEMES), proptest::option::of(junk()), host, port, params, junk()).prop_map(|(scheme, user, host, port, params, name)| {
        let user = user.map(|u| format!("{u}@")).unwrap_or_default();
        format!("{scheme}://{user}{host}:{port}?{params}#{name}")
    });
    // The forms whose whole body is base64.
    let encoded = (select(&["vmess", "ss"][..]), prop_oneof![vmess_json().prop_map(|v| v.to_string()), junk()], junk())
        .prop_map(|(scheme, body, rest)| format!("{scheme}://{}{rest}", STANDARD.encode(body)));
    let import = (select(&["kova://import/", "kova://import?url=", "kova://install-config?url="][..]), junk())
        .prop_map(|(head, rest)| format!("{head}{rest}"));
    prop_oneof![5 => uri, 2 => encoded, 1 => import, 1 => any::<String>()]
}

fn vmess_json() -> impl Strategy<Value = Value> {
    const KEYS: &[&str] = &["add", "port", "id", "ps", "aid", "scy", "net", "path", "host", "tls", "sni", "alpn", "fp", "pcs"];
    let value = prop_oneof![
        junk().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        select(&["443", "tls", "ws", "grpc", "h2", "xhttp"][..]).prop_map(Value::from),
        Just(Value::Null),
        Just(json!([1])),
    ];
    proptest::collection::vec((select(KEYS), value), 0..10).prop_map(|f| Value::Object(f.into_iter().map(|(k, v)| (k.to_string(), v)).collect()))
}

/// Any JSON, with the keys the Xray and sing-box readers look at.
fn panel_json() -> impl Strategy<Value = Value> {
    const KEYS: &[&str] = &[
        "outbounds", "protocol", "Protocol", "type", "tag", "remarks", "settings", "vnext", "servers", "users", "address", "port", "id",
        "password", "method", "streamSettings", "StreamSettings", "sockopt", "dialerProxy", "network", "security", "tlsSettings",
        "realitySettings", "wsSettings", "grpcSettings", "xhttpSettings", "serverName", "publicKey", "secretKey", "peers", "endpoint",
        "reserved", "mtu", "mux", "fragment", "server", "server_port", "uuid", "tls", "transport", "multiplex", "enabled", "alpn",
        "certificates", "certificateFile", "headers", "sendThrough", "proxySettings",
    ];
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        select(
            &[
                "vless", "vmess", "trojan", "shadowsocks", "socks", "http", "wireguard", "masque", "freedom", "tuic", "hysteria2",
                "ws", "grpc", "tls", "reality", "443", "a.example", "[::1]:1", "x:65536", "",
            ][..]
        )
        .prop_map(Value::from),
        junk().prop_map(Value::from),
    ];
    leaf.prop_recursive(6, 64, 6, |inner| {
        prop_oneof![
            proptest::collection::vec(inner.clone(), 0..3).prop_map(Value::from),
            proptest::collection::vec((select(KEYS), inner), 0..6).prop_map(|f| Value::Object(f.into_iter().map(|(k, v)| (k.to_string(), v)).collect())),
        ]
    })
}

/// A subscription body in each of the formats, some of them broken.
fn body() -> impl Strategy<Value = String> {
    let list = proptest::collection::vec(link(), 0..5).prop_map(|l| l.join("\n"));
    let xray = proptest::collection::vec(panel_json(), 0..3).prop_map(|o| json!({ "remarks": "R", "outbounds": o }).to_string());
    let json_list = proptest::collection::vec(panel_json(), 0..3).prop_map(|o| json!([{ "outbounds": o }]).to_string());
    const CLASH_KEYS: &[&str] = &[
        "name", "type", "server", "port", "uuid", "password", "cipher", "network", "tls", "servername", "alpn", "ws-opts", "h2-opts",
        "grpc-opts", "xhttp-opts", "reality-opts", "ech-opts", "smux", "plugin", "plugin-opts", "up", "down", "fingerprint", "udp",
    ];
    let clash_value = prop_oneof![
        text(&["vless", "vmess", "trojan", "ss", "hysteria2", "tuic", "wireguard", "anytls", "socks5", "http", "ssr", "443", "70000", "ws", "true", "[a, b]", "{path: /, headers: {Host: a}}", "{enabled: true}"]),
        junk().prop_map(|j| format!("'{}'", j.replace('\'', "''"))),
    ];
    let proxy = proptest::collection::vec((select(CLASH_KEYS), clash_value), 0..8)
        .prop_map(|f| flow_map(f.into_iter().map(|(k, v)| Some((k.to_string(), v))).collect()));
    let yaml = proptest::collection::vec(proxy, 0..3).prop_map(|p| format!("proxies: [{}]\n", p.join(", ")));
    const CONF_KEYS: &[&str] = &["PrivateKey", "PublicKey", "PresharedKey", "Address", "Endpoint", "MTU", "Reserved", "Jc"];
    let conf_value = prop_oneof![text(&["a.example:51820", "[::1]:1", ":1", "x:70000", "1,2,3", "10.0.0.2/32, fd00::2", "1280"]), junk()];
    let conf_line = prop_oneof![
        select(&["[Interface]", "[Peer]", "[peer]", "[", ""][..]).prop_map(String::from),
        (select(CONF_KEYS), conf_value).prop_map(|(k, v)| format!("{k} = {v}")),
    ];
    let conf = proptest::collection::vec(conf_line, 0..14).prop_map(|l| format!("[Interface]\n{}", l.join("\n")));
    let encoded = proptest::collection::vec(link(), 0..4).prop_map(|l| STANDARD.encode(l.join("\n")));
    let title = proptest::collection::vec(any::<u8>(), 0..200).prop_map(|b| String::from_utf8_lossy(&b).into_owned());
    prop_oneof![list, xray, json_list, yaml, conf, encoded, title, any::<String>(), panel_json().prop_map(|v| v.to_string())]
}

/// What the app does next with parsed servers: plan the cores and write their configs.
fn use_nodes(nodes: &[Node]) {
    let opts = RuntimeOptions { local_password: "local".into(), anti_dpi: true, anti_dpi_port: Some(17100), ..Default::default() };
    for pref in [CorePreference::Auto, CorePreference::Mihomo, CorePreference::Xray] {
        let plan = plan(nodes, pref);
        let _ = gen_mihomo::from_nodes(nodes, &plan, &Bridges::new(), &opts);
    }
    let bridged: Vec<(&Node, u16)> = nodes.iter().zip(17000u16..).collect();
    let _ = gen_xray::full(nodes, &Selection::Auto, &opts);
    let _ = gen_xray::sidecar(&bridged, &opts);
    let _ = gen_shoes::config(&bridged, &opts);
    for n in nodes {
        let _ = clash::to_clash(n);
        let _ = gen_xray::outbound(n);
        let _ = (n.protocol_label(), n.transport_label());
        if let Some(link) = links::to_link(n) {
            let _ = links::parse_link(&link);
        }
    }
}

proptest! {
    #![proptest_config(config())]

    /// With LAN sharing off nothing listens beyond this computer, and with it on or off
    /// no stripped key is left, however the profile spells, tags or merges it.
    #[test]
    fn a_profile_never_gets_what_kova_keeps(raw in profile(), opts in options()) {
        let merged = merge_clash(&raw, &opts);
        let service = sanitize_for_service(&raw);
        // A tag of the document's own is refused outright, never interpreted.
        if raw.contains("!x ") {
            prop_assert!(merged.is_err() && service.is_err(), "a tagged document was taken:\n{raw}");
        }
        read_profile(&raw, &opts);
    }

    #[test]
    fn any_text_as_a_profile(raw in any::<String>(), opts in options()) {
        read_profile(&raw, &opts);
    }

    /// Mostly YAML punctuation, to get deeper into the reader than random text does.
    #[test]
    fn yaml_soup_as_a_profile(raw in "([a-z<*&!%?|>#:'\", {}\\[\\]\n.0-9-]|listeners|tunnels|dns|proxies|proxy-providers|<<: |: |- ){0,60}", opts in options()) {
        read_profile(&raw, &opts);
    }

    #[test]
    fn share_links_never_panic(link in link()) {
        let _ = links::from_app_link(&link);
        let _ = links::b64_decode(&link);
        let _ = links::normalise_pin(&link);
        let _ = subscription::parse_userinfo(&link);
        let _ = subscription::decode_title(&link);
        if let Ok(node) = links::parse_link(&link) {
            use_nodes(&[node]);
        }
    }

    #[test]
    fn headers_never_panic(header in "(upload|download|total|expire|base64:|=|;| |[0-9.eE+-]|\\PC){0,40}") {
        let info = subscription::parse_userinfo(&header);
        prop_assert!(info.expire.is_none_or(|e| (1..=253_402_300_799).contains(&e)));
        let _ = subscription::decode_title(&header);
    }

    #[test]
    fn subscriptions_never_panic(body in body()) {
        if let Ok(parsed) = subscription::parse(&body) {
            use_nodes(&parsed.nodes);
        }
    }

    #[test]
    fn panel_json_never_panics(doc in panel_json(), wrapped in any::<bool>()) {
        let doc = if wrapped { json!({ "outbounds": [doc] }) } else { doc };
        let _ = xray_json::looks_like(&doc);
        let (mut nodes, _) = xray_json::parse(&doc);
        nodes.extend(singbox::parse_outbounds(&doc).0);
        use_nodes(&nodes);
    }
}

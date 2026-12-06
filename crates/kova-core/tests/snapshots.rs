//! Snapshots of the configs Kova writes for the cores, so that a change to a generator
//! shows up as a reviewable difference in `tests/snapshots/`. Every secret and port here
//! is a fixed made-up value, so the output is the same on every run.
//!
//! After a change that is meant: run the tests with `INSTA_UPDATE=always`, then read the
//! difference Git shows before keeping it (or use `cargo insta review`, if installed).

use kova_core::RuntimeOptions;
use kova_core::compat::{CorePreference, plan};
use kova_core::gen_mihomo::{Bridges, from_nodes, merge_clash, sanitize_for_service};
use kova_core::gen_xray::{self, Selection};
use kova_core::links::parse_link;
use kova_core::options::{Preset, Rule, RuleKind, TunOptions};
use kova_core::Node;

fn nodes() -> Vec<Node> {
    [
        "vless://b831381d-6324-4d53-ad4f-8cda48b30811@a.example:443?security=reality&sni=front.example&pbk=PUBLICKEY&sid=ab12&flow=xtls-rprx-vision&type=tcp#NL%20Reality",
        "trojan://password@b.example:443?type=ws&path=%2Fws&host=cdn.example&sni=b.example#DE%20WebSocket",
        "ss://YWVzLTI1Ni1nY206cGFzc3dvcmQ@c.example:8388#US%20Shadowsocks",
        "hysteria2://password@d.example:443?sni=d.example&obfs=salamander&obfs-password=obfs#JP%20Hysteria2",
        "vless://b831381d-6324-4d53-ad4f-8cda48b30811@e.example:443?security=tls&type=xhttp&path=%2Fx#FI%20XHTTP",
    ]
    .iter()
    .map(|l| parse_link(l).expect("a valid link"))
    .collect()
}

fn options() -> RuntimeOptions {
    RuntimeOptions { secret: "snapshot-controller-secret-000000".into(), local_password: "snapshot-local-password".into(), ..Default::default() }
}

fn everything_on() -> RuntimeOptions {
    RuntimeOptions {
        allow_lan: true,
        tun: TunOptions { enabled: true, ..Default::default() },
        presets: vec![Preset::BlockAds, Preset::DirectRu],
        custom_rules: vec![
            Rule { kind: RuleKind::DomainSuffix, value: "netflix.com".into(), target: "country:US".into(), disabled: false },
            Rule { kind: RuleKind::ProcessName, value: "game.exe".into(), target: "DIRECT".into(), disabled: false },
        ],
        anti_dpi: true,
        anti_dpi_port: Some(17100),
        ..options()
    }
}

/// Mihomo turns `auto-redirect` on only on Linux; the rest is the same everywhere.
fn same_on_every_system(config: String) -> String {
    config.replace("auto-redirect: true", "auto-redirect: '<on Linux>'").replace("auto-redirect: false", "auto-redirect: '<on Linux>'")
}

fn mihomo(opts: &RuntimeOptions) -> String {
    let nodes = nodes();
    let plan = plan(&nodes, CorePreference::Auto);
    // The XHTTP server is one Mihomo reaches through the local Xray.
    let bridges = Bridges::from([("FI XHTTP".to_string(), 17001)]);
    same_on_every_system(from_nodes(&nodes, &plan, &bridges, opts))
}

const CLASH: &str = r#"
port: 7000
socks-port: 7001
external-ui: ui
external-controller: 0.0.0.0:9090
secret: the-profile's-own
interface-name: eth0
ntp: {enable: true, server: time.example, write-to-system: true}
listeners:
  - {name: lan, type: mixed, port: 7002, listen: 0.0.0.0, users: []}
  - {name: tun, type: tun}
tunnels:
  - tcp,0.0.0.0:6553,1.1.1.1:53,Proxy
proxies:
  - {name: NL Trojan, type: trojan, server: a.example, port: 443, password: password}
  - {name: RU Reality, type: vless, server: b.example, port: 443, uuid: b831381d-6324-4d53-ad4f-8cda48b30811, tls: true, reality-opts: {public-key: PUBLICKEY}}
proxy-providers:
  more: {type: http, url: "https://sub.example/list", path: ./mine.yaml}
proxy-groups:
  - {name: Proxy, type: select, proxies: [NL Trojan, RU Reality], use: [more]}
rule-providers:
  blocked: {type: http, behavior: domain, url: "https://rules.example/blocked", path: ./GeoSite.dat}
rules:
  - DOMAIN-SUFFIX,work.example,DIRECT
  - RULE-SET,blocked,Proxy
  - MATCH,Proxy
"#;

#[test]
fn mihomo_from_links() {
    insta::assert_snapshot!(mihomo(&options()));
}

#[test]
fn mihomo_from_links_with_tun_lan_sharing_and_anti_dpi() {
    insta::assert_snapshot!(mihomo(&everything_on()));
}

#[test]
fn mihomo_from_a_clash_profile() {
    insta::assert_snapshot!(same_on_every_system(merge_clash(CLASH, &options()).expect("merged")));
}

#[test]
fn mihomo_from_a_clash_profile_for_blocked_sites_only() {
    let opts = RuntimeOptions {
        presets: vec![Preset::ProxyBlockedRu],
        apply_rules_to_clash_profiles: true,
        hidden_countries: vec!["RU".into()],
        ..options()
    };
    insta::assert_snapshot!(same_on_every_system(merge_clash(CLASH, &opts).expect("merged")));
}

#[test]
fn mihomo_for_the_service() {
    let merged = merge_clash(CLASH, &everything_on()).expect("merged");
    insta::assert_snapshot!(same_on_every_system(sanitize_for_service(&merged).expect("taken")));
}

#[test]
fn xray_in_front() {
    insta::assert_snapshot!(gen_xray::full(&nodes(), &Selection::Auto, &options()));
}

#[test]
fn xray_in_front_with_a_chosen_server_lan_sharing_and_anti_dpi() {
    insta::assert_snapshot!(gen_xray::full(&nodes(), &Selection::Node("DE WebSocket".into()), &everything_on()));
}

#[test]
fn xray_sidecar() {
    let nodes = nodes();
    let bridged: Vec<(&Node, u16)> = vec![(&nodes[4], 17001)];
    insta::assert_snapshot!(gen_xray::sidecar(&bridged, &everything_on()));
}

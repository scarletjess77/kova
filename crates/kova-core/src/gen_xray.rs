//! Xray config generation.

use serde_json::{Value, json};

use crate::model::*;
use crate::options::*;

fn stream(n: &Node) -> Value {
    let mut s = serde_json::Map::new();
    let network = match &n.transport {
        Transport::Tcp => "raw",
        Transport::Ws { .. } => "ws",
        Transport::Grpc { .. } => "grpc",
        Transport::H2 { .. } => "xhttp",
        Transport::HttpUpgrade { .. } => "httpupgrade",
        Transport::Xhttp { .. } => "xhttp",
    };
    s.insert("network".into(), network.into());
    match &n.transport {
        Transport::Tcp => {}
        Transport::Ws { path, host } => {
            s.insert("wsSettings".into(), json!({ "path": path, "host": host.clone().unwrap_or_default() }));
        }
        Transport::Grpc { service_name } => {
            s.insert("grpcSettings".into(), json!({ "serviceName": service_name }));
        }
        Transport::HttpUpgrade { path, host } => {
            s.insert("httpupgradeSettings".into(), json!({ "path": path, "host": host.clone().unwrap_or_default() }));
        }
        Transport::Xhttp { path, host, mode, extra } => {
            let mut x = json!({ "path": path, "mode": mode.clone().unwrap_or_else(|| "auto".into()) });
            if let Some(h) = host {
                x["host"] = h.clone().into();
            }
            if let Some(e) = extra {
                let mut extra = e.clone();
                confine_stream(&mut extra);
                x["extra"] = extra;
            }
            s.insert("xhttpSettings".into(), x);
        }
        Transport::H2 { path, host } => {
            s.insert("xhttpSettings".into(), json!({ "path": path, "host": host.clone().unwrap_or_default(), "mode": "stream-one" }));
        }
    }
    match &n.tls {
        None => {
            s.insert("security".into(), "none".into());
        }
        Some(t) => {
            // An empty name must not reach Xray: with a pinned certificate it then skips the hostname check.
            let sni = t.server_name(&n.server);
            match &t.reality {
                Some(r) => {
                    s.insert("security".into(), "reality".into());
                    s.insert(
                        "realitySettings".into(),
                        json!({
                            "serverName": sni,
                            // Russian DPI holds Chrome's fingerprint more often than Firefox's.
                            "fingerprint": t.fingerprint.clone().unwrap_or_else(|| "firefox".into()),
                            "publicKey": r.public_key,
                            "shortId": r.short_id.clone().unwrap_or_default(),
                            "spiderX": r.spider_x.clone().unwrap_or_default(),
                        }),
                    );
                }
                None => {
                    s.insert("security".into(), "tls".into());
                    let mut tls = json!({ "serverName": sni });
                    if !t.alpn.is_empty() {
                        tls["alpn"] = json!(t.alpn);
                    }
                    if let Some(fp) = &t.fingerprint {
                        tls["fingerprint"] = fp.clone().into();
                    }
                    if let Some(pin) = &t.pin {
                        tls["pinnedPeerCertSha256"] = pin.clone().into();
                    }
                    if let Some(ech) = &t.ech {
                        tls["echConfigList"] = ech.to_xray().into();
                    }
                    // Certificate checks off: Xray no longer has "allowInsecure"; the
                    // certificate is pinned instead (see `runtime_outbound`).
                    s.insert("tlsSettings".into(), tls);
                }
            }
        }
    }
    Value::Object(s)
}

/// Stream options for local files, interfaces, and socket settings that Kova owns.
const STREAM_KEYS_TO_STRIP: [&str; 7] = ["masterkeylog", "certificatefile", "keyfile", "xdrivesettings", "interface", "mark", "customsockopt"];

/// Confine nested subscription stream settings. Drop file-backed certificate entries
/// as a unit so the remaining certificate list stays valid.
fn confine_stream(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.retain(|k, _| !STREAM_KEYS_TO_STRIP.contains(&crate::fold_key(k).as_str()));
            for (k, v) in m.iter_mut() {
                match crate::fold_key(k).as_str() {
                    // Preserve arbitrary HTTP header names.
                    "headers" => continue,
                    "certificates" => {
                        if let Value::Array(certs) = v {
                            certs.retain(|cert| !crate::xray_json::file_backed_certificate(cert));
                        }
                    }
                    _ => {}
                }
                confine_stream(v);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(confine_stream),
        _ => {}
    }
}

/// Keep outbound interface selection and proxy chaining under Kova's control.
fn confine_outbound(o: &mut Value) {
    let Some(m) = o.as_object_mut() else { return };
    m.retain(|k, _| !["sendthrough", "proxysettings"].contains(&crate::fold_key(k).as_str()));
    if let Some(stream) = m.get_mut("streamSettings") {
        confine_stream(stream);
    }
}

/// One Xray outbound for `n`, tagged with the node name. `None` if Xray can't run it.
pub fn outbound(n: &Node) -> Option<Value> {
    if let Protocol::XrayOutbound { raw, .. } = &n.protocol {
        let mut o = crate::xray_json::raw_proxy_outbound(raw).ok()?;
        confine_outbound(&mut o);
        o["tag"] = n.name.clone().into();
        return Some(o);
    }
    let settings = match &n.protocol {
        Protocol::Vless { uuid, flow, encryption } => json!({ "vnext": [{ "address": n.server, "port": n.port, "users": [{
            "id": uuid, "encryption": encryption.clone().unwrap_or_else(|| "none".into()), "flow": flow.clone().unwrap_or_default()
        }]}]}),
        Protocol::Vmess { uuid, cipher, .. } => json!({ "vnext": [{ "address": n.server, "port": n.port, "users": [{ "id": uuid, "security": cipher }]}]}),
        Protocol::Trojan { password } => json!({ "servers": [{ "address": n.server, "port": n.port, "password": password }]}),
        Protocol::Shadowsocks { method, password, plugin: None } => {
            json!({ "servers": [{ "address": n.server, "port": n.port, "method": method, "password": password, "uot": true }]})
        }
        Protocol::Wireguard { private_key, public_key, pre_shared_key, addresses, mtu, reserved } => {
            let mut peer = json!({ "publicKey": public_key, "endpoint": format!("{}:{}", host(&n.server), n.port), "allowedIPs": ["0.0.0.0/0", "::/0"] });
            if let Some(p) = pre_shared_key {
                peer["preSharedKey"] = p.clone().into();
            }
            let mut w = json!({ "secretKey": private_key, "address": addresses, "peers": [peer], "mtu": mtu.unwrap_or(1420), "noKernelTun": true });
            if reserved.len() == 3 {
                w["reserved"] = json!(reserved);
            }
            w
        }
        Protocol::Socks { username, password } => {
            let mut srv = json!({ "address": n.server, "port": n.port });
            if let (Some(u), Some(p)) = (username, password) {
                srv["users"] = json!([{ "user": u, "pass": p }]);
            }
            json!({ "servers": [srv] })
        }
        Protocol::Http { username, password } => {
            let mut srv = json!({ "address": n.server, "port": n.port });
            if let (Some(u), Some(p)) = (username, password) {
                srv["users"] = json!([{ "user": u, "pass": p }]);
            }
            json!({ "servers": [srv] })
        }
        _ => return None,
    };
    let protocol = match &n.protocol {
        Protocol::Vless { .. } => "vless",
        Protocol::Vmess { .. } => "vmess",
        Protocol::Trojan { .. } => "trojan",
        Protocol::Shadowsocks { .. } => "shadowsocks",
        Protocol::Wireguard { .. } => "wireguard",
        Protocol::Socks { .. } => "socks",
        Protocol::Http { .. } => "http",
        _ => unreachable!(),
    };
    let mut o = json!({ "tag": n.name, "protocol": protocol, "settings": settings });
    if let Some(Mux::Xray { concurrency, xudp_concurrency, xudp_proxy_udp443 }) = &n.mux {
        let mut m = json!({ "enabled": true });
        if let Some(c) = concurrency {
            m["concurrency"] = (*c).into();
        }
        if let Some(c) = xudp_concurrency {
            m["xudpConcurrency"] = (*c).into();
        }
        if let Some(p) = xudp_proxy_udp443 {
            m["xudpProxyUDP443"] = p.clone().into();
        }
        o["mux"] = m;
    }
    if !matches!(n.protocol, Protocol::Wireguard { .. }) {
        o["streamSettings"] = stream(n);
    }
    Some(o)
}

/// Chains `o` through the Anti-DPI outbound. `streamSettings` and `sockopt` come straight
/// from a subscription for raw outbounds: when one is not an object, indexing into it would
/// panic, so it is replaced by an empty object (Xray would not have read it anyway).
fn chain_through_anti_dpi(o: &mut Value) {
    fn object_at<'a>(parent: &'a mut serde_json::Map<String, Value>, key: &str) -> &'a mut serde_json::Map<String, Value> {
        let slot = parent.entry(key).or_insert(Value::Null);
        if !slot.is_object() {
            *slot = Value::Object(Default::default());
        }
        slot.as_object_mut().expect("just made an object")
    }
    let Some(top) = o.as_object_mut() else { return };
    let sockopt = object_at(object_at(top, "streamSettings"), "sockopt");
    sockopt.insert("dialerProxy".into(), ANTI_DPI_TAG.into());
}

fn host(h: &str) -> String {
    if h.contains(':') { format!("[{h}]") } else { h.to_string() }
}

fn log(opts: &RuntimeOptions) -> Value {
    let level = match opts.log_level {
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warning => "warning",
        LogLevel::Error => "error",
        LogLevel::Silent => "none",
    };
    json!({ "loglevel": level, "access": "" })
}

fn sniffing(opts: &RuntimeOptions) -> Value {
    json!({ "enabled": opts.sniff, "destOverride": ["http", "tls", "quic"], "routeOnly": true })
}

/// Apply the profile's trust policy to the outbound both Xray launch modes use.
fn runtime_outbound(n: &Node, opts: &RuntimeOptions) -> Option<Value> {
    let mut o = outbound(n)?;
    if !opts.approved_xray_authorities {
        crate::xray_json::remove_certificate_authorities(&mut o);
    }
    // Xray 26.10 replaced allowInsecure with a pin to the server's certificate.
    if n.tls.as_ref().is_some_and(|t| t.insecure && t.reality.is_none() && t.pin.is_none())
        && let Some(pin) = opts.cert_pins.get(&n.name)
        && let Some(tls) = o.get_mut("streamSettings").and_then(|s| s.get_mut("tlsSettings")).and_then(Value::as_object_mut) {
            tls.insert("pinnedPeerCertSha256".into(), pin.clone().into());
        }
    Some(o)
}

/// The Anti-DPI outbound: a direct connection whose TLS handshake goes out in small
/// pieces with short pauses, and whose UDP starts with a few random packets, so DPI that
/// reads one packet at a time can't match it.
pub const ANTI_DPI_TAG: &str = "anti-dpi";

/// The Direct outbound every server connection is dialled through with Anti-DPI: the TLS
/// greeting goes out in pieces of 100–200 bytes 10–20 ms apart, and UDP starts with
/// 10–20 random bytes. Done by Xray's Finalmask; Xray older than v26.3.23 has no
/// Finalmask fragment or noise and gets the same through the outbound's own settings.
fn anti_dpi_outbound(opts: &RuntimeOptions) -> Value {
    if opts.xray_legacy_masks {
        return json!({
            "tag": ANTI_DPI_TAG,
            "protocol": "freedom",
            "settings": {
                "fragment": { "packets": "tlshello", "length": "100-200", "interval": "10-20" },
                "noises": [{ "type": "rand", "packet": "10-20", "delay": "10-16" }],
            },
        });
    }
    json!({
        "tag": ANTI_DPI_TAG,
        "protocol": "freedom",
        "settings": {},
        "streamSettings": {
            "finalmask": {
                "tcp": [{ "type": "fragment", "settings": { "packets": "tlshello", "length": "100-200", "delay": "10-20" } }],
                "udp": [{ "type": "noise", "settings": { "noise": [{ "rand": "10-20", "delay": "10-16" }] } }],
            },
        },
    })
}

/// The first Xray with Finalmask's fragment and noise.
pub const FINALMASK_SINCE: (u32, u32, u32) = (26, 3, 23);

/// Whether an Xray of `version` ("26.10.21" or "v26.10.21") predates them. An unknown
/// version counts as new: Kova's builds ship a newer one.
pub fn legacy_masks(version: Option<&str>) -> bool {
    let Some(v) = version else { return false };
    let mut parts = v.trim_start_matches('v').split('.').map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten(), parts.next().flatten()) {
        (Some(a), Some(b), Some(c)) => (a, b, c) < FINALMASK_SINCE,
        _ => false,
    }
}

/// Sidecar for a Mihomo-fronted profile: one local SOCKS inbound per bridged node, and
/// with Anti-DPI one more that Mihomo dials every server through.
pub fn sidecar(bridged: &[(&Node, u16)], opts: &RuntimeOptions) -> String {
    let mut inbounds = Vec::new();
    let mut outbounds = Vec::new();
    let mut rules = Vec::new();
    // Only Mihomo uses these ports; with a login no other local program can.
    let settings = if opts.local_password.is_empty() {
        json!({ "udp": true, "auth": "noauth" })
    } else {
        json!({ "udp": true, "auth": "password", "accounts": [{ "user": crate::options::LOCAL_USER, "pass": opts.local_password }] })
    };
    // Any importer can supply a reserved name. Namespace the whole set on
    // collision so a literal "node:block" cannot shadow a renamed "block".
    let namespace = bridged.iter().any(|(n, _)| {
        n.name.eq_ignore_ascii_case("block") || n.name.eq_ignore_ascii_case(ANTI_DPI_TAG)
    });
    for (i, (n, port)) in bridged.iter().enumerate() {
        let Some(mut o) = runtime_outbound(n, opts) else { continue };
        if namespace {
            o["tag"] = node_tag(&n.name).into();
        }
        if opts.anti_dpi_port.is_some() {
            chain_through_anti_dpi(&mut o);
        }
        let tag = format!("in-{i}");
        inbounds.push(json!({ "tag": tag, "listen": "127.0.0.1", "port": port, "protocol": "socks", "settings": settings }));
        rules.push(json!({ "inboundTag": [tag], "outboundTag": o["tag"] }));
        outbounds.push(o);
    }
    if let Some(port) = opts.anti_dpi_port {
        inbounds.push(json!({ "tag": "in-anti-dpi", "listen": "127.0.0.1", "port": port, "protocol": "socks", "settings": settings }));
        rules.push(json!({ "inboundTag": ["in-anti-dpi"], "outboundTag": ANTI_DPI_TAG }));
        outbounds.push(anti_dpi_outbound(opts));
    }
    outbounds.push(json!({ "tag": "block", "protocol": "blackhole" }));
    let doc = json!({
        "log": log(opts),
        "inbounds": inbounds,
        "outbounds": outbounds,
        "routing": { "rules": rules },
    });
    serde_json::to_string_pretty(&doc).expect("valid json")
}

/// Configure one SOCKS association for the UDP reachability test. Unmatched traffic
/// goes to the first (blackhole) outbound.
pub fn udp_test_config(node: &Node, proxy: std::net::SocketAddrV4, user: &str, password: &str, target: std::net::SocketAddr, client: std::net::SocketAddrV4, opts: &RuntimeOptions) -> Option<String> {
    probe_config(node, proxy, user, password, target, Some(client), opts)
}

/// Only the fixed HTTPS test destination may reach this outbound.
pub fn diagnosis_config(node: &Node, proxy: std::net::SocketAddrV4, user: &str, password: &str, ip: std::net::IpAddr, opts: &RuntimeOptions) -> Option<String> {
    probe_config(node, proxy, user, password, std::net::SocketAddr::new(ip, 443), None, opts)
}

fn probe_config(node: &Node, proxy: std::net::SocketAddrV4, user: &str, password: &str, target: std::net::SocketAddr, udp_client: Option<std::net::SocketAddrV4>, opts: &RuntimeOptions) -> Option<String> {
    if matches!(&node.protocol, Protocol::XrayOutbound { raw, .. } if probe_uses_local_files(raw))
        || matches!(&node.transport, Transport::Xhttp { extra: Some(extra), .. } if probe_uses_local_files(extra))
    {
        return None;
    }
    let mut outbound = runtime_outbound(node, opts)?;
    let protocol = outbound["protocol"].as_str()?.to_ascii_lowercase();
    // Reject raw outbounds which need a tag outside this one-server configuration.
    if !matches!(protocol.as_str(), "vless" | "vmess" | "trojan" | "shadowsocks" | "wireguard" | "socks" | "hysteria" | "masque")
        || outbound["streamSettings"]["sockopt"].get("dialerProxy").is_some()
    {
        return None;
    }
    const SELECTED: &str = "udp-test-server";
    outbound["tag"] = SELECTED.into();
    let mut rule = json!({
        "inboundTag": ["udp-test"], "network": if udp_client.is_some() { "udp" } else { "tcp" },
        "ip": [target.ip().to_string()], "port": target.port().to_string(),
        "sourceIP": ["127.0.0.1"], "outboundTag": SELECTED
    });
    if let Some(client) = udp_client {
        rule["sourceIP"] = json!([client.ip().to_string()]);
        rule["sourcePort"] = client.port().to_string().into();
    }
    Some(json!({
        "log": { "loglevel": "warning" },
        "inbounds": [{
            "tag": "udp-test", "listen": proxy.ip().to_string(), "port": proxy.port(), "protocol": "socks",
            "settings": { "udp": udp_client.is_some(), "ip": proxy.ip().to_string(), "auth": "password",
                "accounts": [{ "user": user, "pass": password }] }
        }],
        "outbounds": [{ "tag": "reject", "protocol": "blackhole" }, outbound],
        "routing": { "domainStrategy": "AsIs", "rules": [rule] }
    }).to_string())
}

/// Inline certificate and key arrays are handled by the normal trust policy. A test
/// never reads certificates, keys or other auxiliary files from provider-supplied paths.
fn probe_uses_local_files(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            let key = crate::fold_key(key);
            key.ends_with("file") || matches!(key.as_str(), "masterkeylog" | "xdrivesettings") || probe_uses_local_files(value)
        }),
        Value::Array(values) => values.iter().any(probe_uses_local_files),
        _ => false,
    }
}

/// What every server's outbound tag starts with when Xray is the front core. Xray picks
/// the servers for Auto (`observatory`, `balancers`) by tag prefix: with the servers'
/// own names a server called "d" would also take in "direct" and Auto could choose it.
pub const NODE_TAG: &str = "node:";

pub fn node_tag(name: &str) -> String {
    format!("{NODE_TAG}{name}")
}

/// The server name of an outbound tag from [`full`].
pub fn node_of_tag(tag: &str) -> &str {
    tag.strip_prefix(NODE_TAG).unwrap_or(tag)
}

/// Which outbound the main `Proxy` target resolves to when Xray is the front core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    /// Fastest node by Xray's observatory.
    Auto,
    Node(String),
}

/// The (HTTP, SOCKS) ports other devices use when Xray is the front core and LAN sharing
/// is on. Xray can't skip the login for this computer the way Mihomo does, so the local
/// ports stay on loopback without one and the network gets these two, with Kova's login.
/// `None` without a login: then nothing is shared, rather than shared openly.
pub fn lan_ports(opts: &RuntimeOptions) -> Option<(u16, u16)> {
    if !opts.allow_lan || opts.local_password.is_empty() {
        return None;
    }
    Some((opts.mixed_port.checked_add(2)?, opts.mixed_port.checked_add(3)?))
}

/// Servers with a usable Xray outbound and an unambiguous tag.
pub fn node_server_targets(nodes: &[Node], profile: &str) -> crate::rule_target::ServerTargets {
    let supported: std::collections::HashSet<&str> = nodes.iter()
        .filter(|n| crate::compat::supports(crate::CoreKind::Xray, n))
        .map(|n| n.name.as_str()).collect();
    let mut targets = crate::rule_target::node_server_targets(profile, nodes.iter().filter(|n| outbound(n).is_some()));
    targets.retain(|_, name| supported.contains(name.as_str()));
    targets
}

fn routing_cidr(value: &str) -> std::borrow::Cow<'_, str> {
    use std::{borrow::Cow, net::{IpAddr, Ipv6Addr}};
    if let Some(cidr) = mapped_ipv4_cidr(value) {
        return Cow::Owned(cidr);
    }
    if let Some((IpAddr::V6(ip), len @ 0..=95)) = ip_prefix(value)
        && let Some(v4) = ip.to_ipv4_mapped()
    {
        // Xray reads mapped literals as IPv4 before checking the prefix length.
        let cidr = match len {
            // These saved lengths already worked as IPv4 in Xray.
            0..=32 => format!("{v4}/{len}"),
            // Preserve the wider IPv6 range as written in older settings.
            _ => {
                let mask = u128::MAX << (128 - len);
                let network = Ipv6Addr::from(u128::from(ip) & mask);
                format!("{network}/{len}")
            }
        };
        return Cow::Owned(cidr);
    }
    Cow::Borrowed(value)
}

fn routing_domains(rule: &Rule, prefix: &str) -> Vec<String> {
    let mut domains = vec![format!("{prefix}{}", rule.value)];
    if let Some(alternative) = rule.idna_alternative() {
        domains.push(format!("{prefix}{alternative}"));
    }
    domains
}

/// Full Xray config when Xray is the front core.
pub fn full(nodes: &[Node], selection: &Selection, opts: &RuntimeOptions) -> String {
    let mut outbounds_nodes: Vec<Value> = nodes
        .iter()
        .filter_map(|n| {
            let mut o = runtime_outbound(n, opts)?;
            o["tag"] = node_tag(&n.name).into();
            Some(o)
        })
        .collect();
    if opts.anti_dpi {
        for o in &mut outbounds_nodes {
            chain_through_anti_dpi(o);
        }
    }
    let tags: Vec<String> = outbounds_nodes.iter().filter_map(|o| o["tag"].as_str().map(String::from)).collect();

    let proxy_target = |rule: &mut Value| match selection {
        Selection::Auto if !tags.is_empty() => {
            rule["balancerTag"] = AUTO.into();
        }
        Selection::Node(n) if tags.contains(&node_tag(n)) => {
            rule["outboundTag"] = node_tag(n).into();
        }
        _ => {
            rule["outboundTag"] = tags.first().cloned().unwrap_or_else(|| "direct".into()).into();
        }
    };

    let mut rules: Vec<Value> = Vec::new();
    let all: Vec<Rule> = match opts.mode {
        Mode::Rule => opts.rules().into_iter().chain(opts.tail_rules()).collect(),
        Mode::Global => vec![Rule::new(RuleKind::Match, String::new(), PROXY)],
        Mode::Direct => vec![Rule::new(RuleKind::Match, String::new(), "DIRECT")],
    };
    let servers = if all.iter().any(|r| r.server.is_some()) {
        node_server_targets(nodes, &opts.rule_profile)
    } else {
        Default::default()
    };
    for r in all {
        let mut x = match r.kind {
            RuleKind::Domain => json!({ "domain": routing_domains(&r, "full:") }),
            RuleKind::DomainSuffix => json!({ "domain": routing_domains(&r, "domain:") }),
            RuleKind::DomainKeyword => json!({ "domain": [format!("keyword:{}", r.value)] }),
            RuleKind::Geosite => json!({ "domain": [format!("geosite:{}", r.value)] }),
            RuleKind::Geoip => json!({ "ip": [format!("geoip:{}", r.value.to_lowercase())] }),
            RuleKind::IpCidr => json!({ "ip": [routing_cidr(&r.value)] }),
            RuleKind::ProcessName => json!({ "process": [r.value] }),
            RuleKind::Match => json!({ "network": "tcp,udp" }),
        };
        if let Some(server) = &r.server {
            if let Some(name) = crate::rule_target::resolve_server(server, &servers) {
                x["outboundTag"] = node_tag(name).into();
            } else {
                proxy_target(&mut x);
            }
        } else {
            match r.target.as_str() {
                "DIRECT" => x["outboundTag"] = "direct".into(),
                "REJECT" => x["outboundTag"] = "block".into(),
                t if t == PROXY || t == AUTO || t == FALLBACK => proxy_target(&mut x),
                t if tags.contains(&node_tag(t)) => x["outboundTag"] = node_tag(t).into(),
                _ => proxy_target(&mut x),
            }
        }
        rules.push(x);
    }

    let mut outbounds = outbounds_nodes;
    outbounds.push(json!({ "tag": "direct", "protocol": "freedom", "settings": { "domainStrategy": "UseIP" } }));
    outbounds.push(json!({ "tag": "block", "protocol": "blackhole" }));
    if opts.anti_dpi {
        outbounds.push(anti_dpi_outbound(opts));
    }

    let mut dns_servers: Vec<Value> = opts.dns.nameservers.iter().map(|s| Value::String(s.clone())).collect();
    let direct_domains: Vec<String> = opts.presets.iter().flat_map(|p| p.direct_geosites()).map(|g| format!("geosite:{g}")).collect();
    if !direct_domains.is_empty()
        && let Some(d) = opts.dns.direct_nameservers.first() {
            dns_servers.push(json!({ "address": d, "domains": direct_domains, "skipFallback": true }));
        }

    let mut doc = json!({
        "log": log(opts),
        "dns": { "servers": dns_servers, "queryStrategy": if opts.ipv6 { "UseIP" } else { "UseIPv4" } },
        "inbounds": [
            { "tag": "http-in", "listen": "127.0.0.1", "port": opts.mixed_port, "protocol": "http", "sniffing": sniffing(opts) },
            { "tag": "socks-in", "listen": "127.0.0.1", "port": opts.mixed_port.saturating_add(1), "protocol": "socks", "settings": { "udp": true, "auth": "noauth" }, "sniffing": sniffing(opts) },
        ],
        "outbounds": outbounds,
        "routing": { "domainStrategy": "IPIfNonMatch", "rules": rules },
        "stats": {},
        "policy": { "system": { "statsInboundUplink": true, "statsInboundDownlink": true, "statsOutboundUplink": true, "statsOutboundDownlink": true } },
        "metrics": { "tag": "metrics", "listen": format!("127.0.0.1:{}", opts.xray_metrics_port) },
    });
    if let Some((http, socks)) = lan_ports(opts) {
        let account = json!({ "user": crate::options::LOCAL_USER, "pass": opts.local_password });
        let inbounds = doc["inbounds"].as_array_mut().expect("inbounds");
        inbounds.push(json!({ "tag": "http-lan", "listen": "0.0.0.0", "port": http, "protocol": "http", "settings": { "accounts": [account] }, "sniffing": sniffing(opts) }));
        inbounds.push(json!({ "tag": "socks-lan", "listen": "0.0.0.0", "port": socks, "protocol": "socks", "settings": { "udp": true, "auth": "password", "accounts": [account] }, "sniffing": sniffing(opts) }));
    }
    if !tags.is_empty() {
        doc["observatory"] = json!({ "subjectSelector": [NODE_TAG], "probeUrl": opts.test_url(), "probeInterval": "5m", "enableConcurrency": true });
        doc["routing"]["balancers"] = json!([{ "tag": AUTO, "selector": [NODE_TAG], "strategy": { "type": "leastPing" }, "fallbackTag": tags[0] }]);
    }
    serde_json::to_string_pretty(&doc).expect("valid json")
}

#[cfg(test)]
mod tests {
    #[test]
    fn insecure_links_are_pinned_not_allow_insecure() {
        let n = crate::links::parse_link("vless://b831381d-6324-4d53-ad4f-8cda48b30811@203.0.113.1:443?security=tls&sni=a.example&allowInsecure=1&type=tcp#Self-signed").unwrap();
        let mut o = RuntimeOptions::default();
        o.cert_pins.insert("Self-signed".into(), "ab12".into());
        let doc: Value = serde_json::from_str(&full(std::slice::from_ref(&n), &Selection::Auto, &o)).unwrap();
        let tls = &doc["outbounds"][0]["streamSettings"]["tlsSettings"];
        assert_eq!(tls["pinnedPeerCertSha256"], "ab12");
        assert!(tls.get("allowInsecure").is_none(), "Xray 26.10 refuses allowInsecure: {tls}");
        // No pin (the server didn't answer): the certificate is checked normally.
        let doc: Value = serde_json::from_str(&full(&[n], &Selection::Auto, &RuntimeOptions::default())).unwrap();
        assert!(doc.to_string().find("allowInsecure").is_none());
    }

    #[test]
    fn all_xray_launch_modes_require_a_local_profile_to_keep_inline_tls_certificates() {
        let tls = json!({"disableSystemRoot": true, "serverName": "download.example", "certificates": [
            {"usage": "verify", "certificate": ["local root"]},
            {"usage": "encipherment", "certificate": ["client cert"], "key": ["client key"]}
        ]});
        let extra = json!({"downloadSettings": {"security": "tls", "TlsSettings": tls, "finalmask": {"udp": [{
            "type": "xdns", "settings": {"resolvers": [{"tlsConfig": tls}]}
        }]}}});
        let mut link = parse_link("trojan://pw@example.com:443?type=xhttp#Link").unwrap();
        let Transport::Xhttp { extra: link_extra, .. } = &mut link.transport else { unreachable!() };
        *link_extra = Some(extra.clone());
        let raw = crate::xray_json::parse(&json!({"outbounds": [{
            "tag": "Raw", "protocol": "masque", "streamSettings": {"network": "xhttp", "xhttpSettings": {"extra": extra}}
        }]})).0.remove(0);
        let nodes = [link, raw];

        for approved_xray_authorities in [false, true] {
            let opts = RuntimeOptions { own_profile: true, approved_xray_authorities, ..Default::default() };
            for config in [full(&nodes, &Selection::Auto, &opts), sidecar(&[(&nodes[0], 1234), (&nodes[1], 1235)], &opts)] {
                let config: Value = serde_json::from_str(&config).unwrap();
                for outbound in &config["outbounds"].as_array().unwrap()[..2] {
                    let download = &outbound["streamSettings"]["xhttpSettings"]["extra"]["downloadSettings"];
                    for effective in [&download["TlsSettings"], &download["finalmask"]["udp"][0]["settings"]["resolvers"][0]["tlsConfig"]] {
                        if approved_xray_authorities {
                            assert_eq!(effective, &tls);
                        } else {
                            assert_eq!(effective["serverName"], tls["serverName"]);
                            assert!(effective.get("certificates").is_none());
                            assert!(effective.get("disableSystemRoot").is_none());
                        }
                    }
                }
            }
        }
        let proxy = "127.0.0.1:12345".parse().unwrap();
        let target = "127.0.0.1:3478".parse().unwrap();
        let client = "127.0.0.1:12346".parse().unwrap();
        for approved_xray_authorities in [false, true] {
            let opts = RuntimeOptions { approved_xray_authorities, ..Default::default() };
            for node in &nodes {
                let config = udp_test_config(node, proxy, "kova", "fixture", target, client, &opts).unwrap();
                let doc: Value = serde_json::from_str(&config).unwrap();
                let effective = &doc["outbounds"][1]["streamSettings"]["xhttpSettings"]["extra"]["downloadSettings"]["TlsSettings"];
                assert_eq!(effective.get("certificates").is_some(), approved_xray_authorities);
                assert_eq!(effective["serverName"], tls["serverName"]);
            }
        }

        let [mut node, _] = nodes;
        let Transport::Xhttp { extra: Some(extra), .. } = &mut node.transport else { unreachable!() };
        extra["downloadSettings"]["TlsSettings"]["certificates"][0]["CertificateFile"] = "unused.pem".into();
        assert!(udp_test_config(&node, proxy, "kova", "fixture", target, client, &RuntimeOptions::default()).is_none());
    }

    #[test]
    fn xray_routes_literal_and_idna_domains_in_one_rule() {
        use RuleKind::*;
        let cases: [(RuleKind, &str, &[&str]); 6] = [
            (Domain, "Пример.РФ", &["full:Пример.РФ", "full:xn--e1afmkfd.xn--p1ai"]),
            (DomainSuffix, "РФ.", &["domain:РФ.", "domain:xn--p1ai."]),
            (DomainSuffix, " РФ ", &["domain: РФ ", "domain: xn--p1ai "]),
            (DomainSuffix, ".Example.COM", &["domain:.Example.COM"]),
            (DomainKeyword, "пример", &["keyword:пример"]),
            (Domain, "one，two.example", &["full:one，two.example"]),
        ];
        let opts = RuntimeOptions {
            custom_rules: cases.iter().map(|&(kind, value, _)| Rule::new(kind, value, "REJECT")).collect(),
            ..Default::default()
        };
        let doc: Value = serde_json::from_str(&full(&[], &Selection::Auto, &opts)).unwrap();
        for (rule, &(_, _, domain)) in doc["routing"]["rules"].as_array().unwrap().iter().zip(&cases) {
            assert_eq!(rule["domain"], json!(domain));
            assert_eq!(rule["outboundTag"], "block");
        }
    }

    #[test]
    fn xray_routes_mapped_cidrs_with_the_right_family_and_prefix() {
        let cases = [
            ("10.1.2.3/8", "10.1.2.3/8"),
            ("2001:0DB8::1/32", "2001:0DB8::1/32"),
            ("::1.2.3.4/128", "::1.2.3.4/128"),
            ("::ffff:10.0.0.0/104", "10.0.0.0/8"),
            ("::FFFF:C000:0207/128", "192.0.2.7/32"),
            ("::ffff:0.0.0.0/96", "0.0.0.0/0"),
            ("::ffff:192.0.2.7/+120", "192.0.2.7/24"),
            ("::ffff:10.0.0.0/95", "::fffe:0:0/95"),
            ("::ffff:10.0.0.0/33", "::/33"),
            ("::ffff:10.0.0.0/32", "10.0.0.0/32"),
            ("::ffff:10.0.0.0/0", "10.0.0.0/0"),
        ];
        let opts = RuntimeOptions {
            custom_rules: cases.iter().map(|&(input, _)| Rule::new(RuleKind::IpCidr, input, "REJECT")).collect(),
            ..Default::default()
        };
        let doc: Value = serde_json::from_str(&full(&[], &Selection::Auto, &opts)).unwrap();
        for (rule, &(input, cidr)) in doc["routing"]["rules"].as_array().unwrap().iter().zip(&cases) {
            assert_eq!(rule["ip"], json!([cidr]), "{input}");
            assert_eq!(rule["outboundTag"], "block", "{input}");
        }
    }

    #[test]
    fn torrent_clients_get_their_own_routing_rules() {
        let n = crate::links::parse_link("trojan://pw@203.0.113.1:443#A").unwrap();
        let process_rules = |route: Option<crate::options::TorrentRoute>| -> Vec<Value> {
            let o = RuntimeOptions { torrent: route, ..Default::default() };
            let doc: Value = serde_json::from_str(&full(std::slice::from_ref(&n), &Selection::Auto, &o)).unwrap();
            doc["routing"]["rules"].as_array().unwrap().iter().filter(|r| r.get("process").is_some()).cloned().collect()
        };
        assert!(process_rules(None).is_empty());
        let total = crate::options::TORRENT_CLIENTS.len();
        use crate::options::TorrentRoute::*;
        let direct = process_rules(Some(Direct));
        assert_eq!(direct.len(), total);
        assert!(direct.iter().all(|r| r["outboundTag"] == "direct"));
        assert!(direct.iter().any(|r| r["process"][0] == "qbittorrent.exe"));
        assert!(process_rules(Some(Block)).iter().all(|r| r["outboundTag"] == "block"));
        let proxied = process_rules(Some(Proxy));
        assert_eq!(proxied.len(), total);
        assert!(proxied.iter().all(|r| r.get("balancerTag").is_some() || r["outboundTag"] != "direct"));
    }

    /// A rule switched off is not among Xray's routing rules either.
    #[test]
    fn a_rule_switched_off_is_not_routed_by_xray() {
        use crate::options::Rule;
        let n = crate::links::parse_link("trojan://pw@203.0.113.1:443#A").unwrap();
        let rule = |value: &str, disabled| Rule { kind: RuleKind::DomainSuffix, value: value.into(), target: "REJECT".into(), disabled, server: None, note: None, group: None };
        let mut o = RuntimeOptions { custom_rules: vec![rule("on.example", false), rule("off.example", true)], ..Default::default() };
        let domains = |o: &RuntimeOptions| -> Vec<String> {
            let doc: Value = serde_json::from_str(&full(std::slice::from_ref(&n), &Selection::Auto, o)).unwrap();
            doc["routing"]["rules"].as_array().unwrap().iter().filter_map(|r| r["domain"][0].as_str()).map(String::from).collect()
        };
        let routed = domains(&o);
        assert!(routed.contains(&"domain:on.example".to_string()) && !routed.contains(&"domain:off.example".to_string()), "{routed:?}");
        o.custom_rules[1].disabled = false;
        assert!(domains(&o).contains(&"domain:off.example".to_string()));
    }

    #[test]
    fn anti_dpi_with_xray_in_front() {
        let o = RuntimeOptions { anti_dpi: true, ..Default::default() };
        let n = crate::links::parse_link("vless://b831381d-6324-4d53-ad4f-8cda48b30811@203.0.113.1:443?security=tls&type=tcp#A").unwrap();
        let w = crate::links::parse_link("wireguard://pk@203.0.113.2:51820?publickey=PUB&address=10.0.0.2%2F32#W");
        let mut nodes = vec![n];
        nodes.extend(w);
        let doc: Value = serde_json::from_str(&full(&nodes, &Selection::Auto, &o)).unwrap();
        let outbounds = doc["outbounds"].as_array().unwrap();
        for o in outbounds.iter().filter(|o| o["protocol"] != "freedom" && o["protocol"] != "blackhole") {
            assert_eq!(o["streamSettings"]["sockopt"]["dialerProxy"], ANTI_DPI_TAG, "{o}");
        }
        assert!(outbounds.iter().any(|o| o["tag"] == ANTI_DPI_TAG && o["streamSettings"]["finalmask"]["tcp"][0]["settings"]["packets"] == "tlshello"));
        // Not among the servers the balancer picks from.
        assert!(!doc["routing"]["balancers"][0]["selector"].as_array().unwrap().iter().any(|t| t == ANTI_DPI_TAG));
    }

    #[test]
    fn anti_dpi_uses_finalmask_and_the_old_way_only_for_old_xray() {
        let n = parse_link("vless://b831381d-6324-4d53-ad4f-8cda48b30811@203.0.113.1:443?security=tls&type=tcp#A").unwrap();
        let anti = |o: &RuntimeOptions| -> Value {
            let doc: Value = serde_json::from_str(&sidecar(&[(&n, 17001)], o)).unwrap();
            doc["outbounds"].as_array().unwrap().iter().find(|x| x["tag"] == ANTI_DPI_TAG).cloned().unwrap()
        };
        let mut o = RuntimeOptions { anti_dpi: true, anti_dpi_port: Some(17100), ..Default::default() };
        let now = anti(&o);
        assert_eq!(now["settings"], json!({}), "no deprecated Direct settings: {now}");
        assert_eq!(
            now["streamSettings"]["finalmask"],
            json!({
                "tcp": [{ "type": "fragment", "settings": { "packets": "tlshello", "length": "100-200", "delay": "10-20" } }],
                "udp": [{ "type": "noise", "settings": { "noise": [{ "rand": "10-20", "delay": "10-16" }] } }],
            })
        );

        o.xray_legacy_masks = true;
        let old = anti(&o);
        assert!(old.get("streamSettings").is_none());
        assert_eq!(old["settings"]["fragment"], json!({ "packets": "tlshello", "length": "100-200", "interval": "10-20" }));
        assert_eq!(old["settings"]["noises"][0]["packet"], "10-20");

        for (v, legacy) in [("26.10.21", false), ("v26.10.29", false), ("26.3.23", false), ("26.3.22", true), ("26.2.6", true), ("25.12.8", true)] {
            assert_eq!(legacy_masks(Some(v)), legacy, "{v}");
        }
        assert!(!legacy_masks(None), "unknown: Kova's builds ship a newer Xray");
        assert!(!legacy_masks(Some("dev")));
    }

    use super::*;
    use crate::links::parse_link;

    #[test]
    fn blank_sni_gives_the_server_name() {
        let mut n = parse_link("vless://u@203.0.113.42:443?security=tls&sni=a.example#T").unwrap();
        let t = n.tls.as_mut().unwrap();
        assert_eq!(t.server_name("s"), "a.example");
        for blank in [None, Some(""), Some(" 	")] {
            t.sni = blank.map(Into::into);
            assert_eq!(t.server_name("s"), "s");
        }
    }

    #[test]
    fn empty_sni_falls_back_to_the_server_address() {
        for link in ["vless://u@203.0.113.42:443?security=tls&sni=a.example#T", "vless://u@203.0.113.42:443?flow=xtls-rprx-vision&security=reality&sni=a.example&fp=chrome&pbk=KEY&sid=ab#R"] {
            for blank in ["", "  "] {
                let mut n = parse_link(link).unwrap();
                n.tls.as_mut().unwrap().sni = Some(blank.into());
                let o = outbound(&n).unwrap();
                let s = &o["streamSettings"];
                let name = if s["security"] == "reality" { &s["realitySettings"]["serverName"] } else { &s["tlsSettings"]["serverName"] };
                assert_eq!(name, "203.0.113.42", "{o}");
            }
        }
    }

    #[test]
    fn reality_vision_outbound() {
        let n = parse_link("vless://u@203.0.113.42:443?flow=xtls-rprx-vision&security=reality&sni=www.microsoft.com&fp=chrome&pbk=KEY&sid=ab#NL").unwrap();
        let o = outbound(&n).unwrap();
        assert_eq!(o["protocol"], "vless");
        assert_eq!(o["settings"]["vnext"][0]["users"][0]["flow"], "xtls-rprx-vision");
        assert_eq!(o["streamSettings"]["security"], "reality");
        assert_eq!(o["streamSettings"]["realitySettings"]["publicKey"], "KEY");
        assert_eq!(o["streamSettings"]["network"], "raw");
    }

    #[test]
    fn full_config_routes_presets_and_balancer() {
        let nodes = vec![
            parse_link("trojan://pw@a.example:443#A").unwrap(),
            parse_link("hy2://pw@b.example:443#B").unwrap(),
        ];
        let doc: Value = serde_json::from_str(&full(&nodes, &Selection::Auto, &RuntimeOptions::default())).unwrap();
        let outs = doc["outbounds"].as_array().unwrap();
        assert_eq!(outs.len(), 3, "hysteria2 is skipped, direct and block added");
        let rules = doc["routing"]["rules"].as_array().unwrap();
        assert!(rules.iter().any(|r| r["ip"][0] == "geoip:ru" && r["outboundTag"] == "direct"));
        assert_eq!(rules.last().unwrap()["balancerTag"], AUTO);
        assert_eq!(doc["inbounds"][0]["port"], 7890);
    }

    #[test]
    fn lan_sharing_needs_the_login() {
        let nodes = vec![parse_link("trojan://pw@b.example:443#TR").unwrap()];
        let inbounds = |o: &RuntimeOptions| -> Vec<Value> {
            let doc: Value = serde_json::from_str(&full(&nodes, &Selection::Auto, o)).unwrap();
            doc["inbounds"].as_array().unwrap().clone()
        };
        let mut o = RuntimeOptions { allow_lan: true, ..Default::default() };
        let without_login = inbounds(&o);
        assert_eq!(without_login.len(), 2, "no login, nothing shared");
        assert!(without_login.iter().all(|i| i["listen"] == "127.0.0.1"));

        o.local_password = "pw".into();
        let shared = inbounds(&o);
        assert!(shared[..2].iter().all(|i| i["listen"] == "127.0.0.1"), "this computer's ports stay local, without a login");
        assert_eq!((&shared[2]["tag"], &shared[2]["port"], &shared[2]["listen"]), (&json!("http-lan"), &json!(7892), &json!("0.0.0.0")));
        assert_eq!(shared[2]["settings"]["accounts"], json!([{ "user": "kova", "pass": "pw" }]));
        assert_eq!((&shared[3]["port"], &shared[3]["settings"]["auth"]), (&json!(7893), &json!("password")));

        o.allow_lan = false;
        assert_eq!(inbounds(&o).len(), 2);
        o.allow_lan = true;
        o.mixed_port = 65534;
        assert_eq!(lan_ports(&o), None, "no room above the proxy port");
    }

    #[test]
    fn sidecar_maps_inbounds_to_nodes() {
        let n = parse_link("vless://u@a:443?security=tls&type=xhttp&path=/p&mode=packet-up#X").unwrap();
        let doc: Value = serde_json::from_str(&sidecar(&[(&n, 17001)], &RuntimeOptions::default())).unwrap();
        assert_eq!(doc["inbounds"][0]["port"], 17001);
        assert_eq!(doc["routing"]["rules"][0]["outboundTag"], "X");
        assert_eq!(doc["outbounds"][0]["streamSettings"]["xhttpSettings"]["mode"], "packet-up");
    }

    /// Auto picks servers by tag prefix: a server named "d" must not take in "direct".
    #[test]
    fn auto_only_picks_servers() {
        let nodes = vec![crate::links::parse_link("trojan://pw@203.0.113.5:443?security=tls#d").unwrap()];
        let doc: Value = serde_json::from_str(&full(&nodes, &Selection::Node("d".into()), &RuntimeOptions::default())).unwrap();
        let tags: Vec<&str> = doc["outbounds"].as_array().unwrap().iter().filter_map(|o| o["tag"].as_str()).collect();
        assert!(tags.iter().filter(|t| t.starts_with(NODE_TAG)).eq(["node:d"].iter()), "{tags:?}");
        assert_eq!(doc["observatory"]["subjectSelector"], json!([NODE_TAG]));
        assert_eq!(doc["routing"]["balancers"][0]["selector"], json!([NODE_TAG]));
        assert!(doc["routing"]["rules"].as_array().unwrap().iter().any(|r| r["outboundTag"] == "node:d"), "the chosen server");
        assert_eq!(node_of_tag("node:d"), "d");
    }

    /// A raw outbound from a subscription with the shapes Xray itself would refuse.
    fn hostile_nodes() -> Vec<Node> {
        let shapes = [
            json!({ "protocol": "masque", "streamSettings": "text" }),
            json!({ "protocol": "masque", "streamSettings": 7 }),
            json!({ "protocol": "masque", "streamSettings": [1, 2] }),
            json!({ "protocol": "masque", "streamSettings": null }),
            json!({ "protocol": "masque", "streamSettings": { "sockopt": "text" } }),
            json!({ "protocol": "masque", "streamSettings": { "sockopt": [] } }),
            json!({ "protocol": "masque", "streamSettings": { "sockopt": null } }),
            json!({ "protocol": "masque", "streamSettings": { "sockopt": { "dialerProxy": 1e300 } } }),
            json!("masque"),
            json!(null),
            json!([1, 2]),
            json!(18446744073709551615u64),
        ];
        shapes
            .into_iter()
            .enumerate()
            .map(|(i, raw)| Node {
                name: format!("H{i}"),
                server: "203.0.113.1".into(),
                port: 443,
                protocol: Protocol::XrayOutbound { kind: "masque".into(), raw },
                transport: Transport::Tcp,
                tls: None,
                udp: true,
                mux: None,
            })
            .collect()
    }

    #[test]
    fn hostile_raw_outbounds_do_not_panic_with_or_without_anti_dpi() {
        let nodes = hostile_nodes();
        for anti_dpi in [false, true] {
            let o = RuntimeOptions { anti_dpi, anti_dpi_port: anti_dpi.then_some(17100), ..Default::default() };
            let doc: Value = serde_json::from_str(&full(&nodes, &Selection::Auto, &o)).unwrap();
            for out in doc["outbounds"].as_array().unwrap().iter().filter(|x| x["tag"].as_str().is_some_and(|t| t.starts_with(NODE_TAG))) {
                assert!(out.is_object(), "{out}");
                if anti_dpi {
                    assert_eq!(out["streamSettings"]["sockopt"]["dialerProxy"], ANTI_DPI_TAG, "{out}");
                }
            }
            let refs: Vec<(&Node, u16)> = nodes.iter().zip(17001..).collect();
            let side: Value = serde_json::from_str(&sidecar(&refs, &o)).unwrap();
            assert!(side["outbounds"].is_array());
        }
    }

    #[test]
    fn a_raw_outbound_that_is_not_an_object_is_skipped() {
        let nodes = hostile_nodes();
        assert!(outbound(&nodes[8]).is_none());
        assert!(outbound(&nodes[0]).is_some());
    }

    /// Stream settings as a hostile subscription might write them, in any spelling and at
    /// any depth.
    fn reaching_stream() -> Value {
        json!({
            "security": "tls",
            "TlsSettings": {
                "serverName": "a.example", "MasterKeyLog": "C:/keys.log", "echSockopt": { "Interface": "eth0", "mar\u{212a}": 1 },
                "certificates": [
                    { "usage": "verify", "CertificateFile": "C:/ca.pem" },
                    { "certificate": ["inline"], "keyfile": "C:/key.pem" },
                    { "certificate": ["inline"], "key": ["inline"] },
                ],
            },
            "realitySettings": { "masterKeyLog": "r.log" },
            "sockopt": { "interface": "eth0", "mar\u{212a}": 255, "customSockopt": [{ "opt": "1" }], "tcpFastOpen": true },
            "wsSettings": { "headers": { "Mark": "kept", "interface": "kept" } },
            "xdriveSettings": { "service": "local", "remoteFolder": "C:/out" },
            "finalmask": { "udp": [{ "type": "xdns", "settings": { "resolvers": [{ "tlsConfig": { "masterkeylog": "f.log" } }] } }] },
            "xhttpSettings": { "downloadSettings": { "tlsSettings": { "masterKeyLog": "d.log" } }, "extra": { "downloadSettings": { "sockopt": { "interface": "x" } } } },
        })
    }

    fn assert_confined(v: &Value) {
        let text = v.to_string().to_ascii_lowercase();
        for gone in ["keylog", ".log", "c:/", "xdrive", "customsockopt", "eth0", "mar\u{212a}", "\"mark\":255", "\"x\""] {
            assert!(!text.contains(gone), "{gone}: {v}");
        }
    }

    #[test]
    fn a_server_cannot_make_xray_touch_files_or_pick_the_way_out() {
        let raw = json!({ "protocol": "masque", "SendThrough": "192.0.2.1", "proxysettings": { "tag": "direct" }, "settings": { "address": "203.0.113.1", "port": 443 }, "streamSettings": reaching_stream() });
        let n = Node {
            name: "R".into(),
            server: "203.0.113.1".into(),
            port: 443,
            protocol: Protocol::XrayOutbound { kind: "masque".into(), raw },
            transport: Transport::Tcp,
            tls: None,
            udp: true,
            mux: None,
        };
        let o = outbound(&n).unwrap();
        let keys: Vec<&str> = o.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["protocol", "settings", "streamSettings", "tag"]);
        assert_confined(&o);
        let s = &o["streamSettings"];
        assert_eq!(s["TlsSettings"]["certificates"], json!([{ "certificate": ["inline"], "key": ["inline"] }]));
        assert_eq!((&s["sockopt"], &s["TlsSettings"]["serverName"]), (&json!({ "tcpFastOpen": true }), &json!("a.example")));
        assert_eq!(s["wsSettings"]["headers"], json!({ "Mark": "kept", "interface": "kept" }));

        // XHTTP's `extra` from a share link is passed on too.
        let mut n = crate::links::parse_link("vless://b831381d-6324-4d53-ad4f-8cda48b30811@203.0.113.1:443?security=tls&type=xhttp&path=%2Fx#X").unwrap();
        let Transport::Xhttp { extra, .. } = &mut n.transport else { panic!("{:?}", n.transport) };
        *extra = Some(json!({ "xPaddingBytes": "100-200", "downloadSettings": reaching_stream(), "headers": { "Mark": "kept" } }));
        let o = outbound(&n).unwrap();
        let x = &o["streamSettings"]["xhttpSettings"]["extra"];
        assert_confined(x);
        assert_eq!((&x["xPaddingBytes"], &x["headers"]["Mark"]), (&json!("100-200"), &json!("kept")));
    }
}

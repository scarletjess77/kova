//! Xray JSON -> [`Node`]: a full Xray config, or a list of them (the "xray-json"
//! subscription format of Remnawave and other panels, one config per server with its name
//! in `remarks`). Each config's proxy outbounds become nodes; utility outbounds (freedom,
//! blackhole, dns) are skipped.

use serde_json::Value;

use crate::model::*;

fn s(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(x) if !x.is_empty() => Some(x.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn port(v: &Value) -> Option<u16> {
    match v.get("port")? {
        Value::Number(n) => n.as_u64().and_then(|p| u16::try_from(p).ok()),
        Value::String(p) => p.parse().ok(),
        _ => None,
    }
}

/// `direct` and `block` are Xray's other names for `freedom` and `blackhole`.
const UTILITY_PROTOCOLS: &[&str] = &["freedom", "direct", "blackhole", "block", "dns", "loopback"];

/// An outbound's protocol. Xray takes it in any case.
fn protocol_of(o: &Value) -> String {
    s(o, "protocol").unwrap_or_default().to_lowercase()
}

fn is_utility(o: &Value) -> bool {
    UTILITY_PROTOCOLS.contains(&protocol_of(o).as_str())
}

pub(crate) fn raw_proxy_outbound(raw: &Value) -> Result<Value, &'static str> {
    if !raw.is_object() {
        return Err("its Xray configuration is not a JSON object");
    }
    let mut outbound = raw.clone();
    spell_outbound(&mut outbound).ok_or("its Xray configuration gives a setting twice")?;
    if is_utility(&outbound) {
        return Err("its Xray protocol is a utility outbound");
    }
    Ok(outbound)
}

/// Canonicalize the keys Kova controls in an outbound. Xray's decoder matches
/// them case-insensitively, so each setting must have a unique spelling.
fn spell_outbound(o: &mut Value) -> Option<()> {
    fn fix(v: &mut Value, names: &[&str]) -> Option<()> {
        let Some(m) = v.as_object_mut() else { return Some(()) };
        for &name in names {
            let wanted = crate::fold_key(name);
            let found: Vec<String> = m.keys().filter(|k| crate::fold_key(k) == wanted).cloned().collect();
            match found.as_slice() {
                [] => {}
                [k] if k == name => {}
                [k] => {
                    let value = m.shift_remove(k)?;
                    m.insert(name.to_string(), value);
                }
                _ => return None,
            }
        }
        Some(())
    }
    fix(o, &["protocol", "tag", "streamSettings"])?;
    if let Some(stream) = o.get_mut("streamSettings") {
        fix(stream, &["sockopt"])?;
        if let Some(sockopt) = stream.get_mut("sockopt") {
            fix(sockopt, &["dialerProxy"])?;
        }
    }
    Some(())
}

/// Whether `doc` is Xray JSON rather than sing-box: Xray outbounds name their `protocol`,
/// sing-box ones their `type`.
pub fn looks_like(doc: &Value) -> bool {
    let config = match doc {
        Value::Array(a) => a.first(),
        d => Some(d),
    };
    config
        .and_then(|c| c.get("outbounds"))
        .and_then(Value::as_array)
        .is_some_and(|o| o.iter().any(|o| o.as_object().is_some_and(|m| m.keys().any(|k| crate::fold_key(k) == "protocol"))))
}

/// Keep Xray's verification roots out of an incoming config on decline. Download
/// transports can have their own TLS settings inside the outbound's stream settings.
pub(crate) fn without_certificate_authorities(body: &str) -> Option<(usize, String)> {
    let mut doc = serde_json::from_str::<Value>(body).ok()?;
    let count = remove_certificate_authorities(&mut doc);
    (count != 0).then(|| (count, doc.to_string()))
}

fn field<'a>(value: &'a Value, name: &str) -> Option<&'a Value> {
    value.as_object()?.iter().rev().find(|(key, _)| crate::fold_key(key) == name).map(|(_, value)| value)
}

/// Only a single advertised ALPN identifies the HTTP version before negotiation.
pub(crate) fn masque_transport(raw: &Value) -> Option<&'static str> {
    let stream = field(raw, "streamsettings")?;
    let tls = field(stream, "tlssettings")?;
    match field(tls, "alpn")?.as_array()?.as_slice() {
        [alpn] if alpn == "h2" => Some("HTTP/2"),
        [alpn] if alpn == "h3" => Some("HTTP/3"),
        _ => None,
    }
}

pub(crate) fn file_backed_certificate(cert: &Value) -> bool {
    cert.as_object().is_some_and(|cert| cert.keys().any(|key| matches!(crate::fold_key(key).as_str(), "certificatefile" | "keyfile")))
}

fn inline_certificate_count(cert: &Value) -> usize {
    if file_backed_certificate(cert) {
        return 0;
    }
    cert.as_object().into_iter().flatten()
        .filter(|(key, _)| crate::fold_key(key) == "certificate")
        .filter_map(|(_, lines)| lines.as_array())
        .map(|lines| {
            let pem = lines.iter().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
            crate::pem_authority_count(&pem)
        }).sum()
}

fn tls_certificate_count(tls: &serde_json::Map<String, Value>) -> usize {
    tls.iter().filter(|(key, _)| crate::fold_key(key) == "certificates")
        .filter_map(|(_, value)| value.as_array()).flatten().map(inline_certificate_count).sum()
}

/// Remove inline certificates from every Xray TLS config. Windows can add them to
/// its trust pool regardless of their usage label. File-backed entries are confined
/// separately by the outbound generator and do not count as added trust.
pub(crate) fn remove_certificate_authorities(value: &mut Value) -> usize {

    match value {
        Value::Object(object) => object.iter_mut().map(|(key, value)| match crate::fold_key(key).as_str() {
            "headers" => 0,
            "tlssettings" | "tlsconfig" => value.as_object_mut().map_or(0, |tls| {
                let count = tls_certificate_count(tls);
                if count != 0 {
                    tls.retain(|key, _| !matches!(crate::fold_key(key).as_str(), "certificates" | "disablesystemroot"));
                }
                count
            }),
            _ => remove_certificate_authorities(value),
        }).sum(),
        Value::Array(values) => values.iter_mut().map(remove_certificate_authorities).sum(),
        _ => 0,
    }
}

/// Count the certificates that the generated outbound can actually use. The broader
/// sanitizer above also removes certificates from unsupported or unused sections.
pub(crate) fn outgoing_certificate_authorities(outbound: &Value) -> usize {
    fn count_tls(tls: Option<&Value>) -> usize {
        tls.and_then(|tls| field(tls, "certificates")).and_then(Value::as_array).into_iter().flatten().map(inline_certificate_count).sum()
    }

    fn count_stream(stream: &Value) -> usize {
        fn is(object: &Value, key: &str, expected: &str) -> bool {
            field(object, key).and_then(Value::as_str).is_some_and(|value| value.eq_ignore_ascii_case(expected))
        }
        let mut count = if is(stream, "security", "tls") { count_tls(field(stream, "tlssettings")) } else { 0 };
        if let Some(mask) = field(stream, "finalmask") {
            for entry in field(mask, "udp").and_then(Value::as_array).into_iter().flatten() {
                if is(entry, "type", "xdns")
                    && let Some(settings) = field(entry, "settings")
                {
                    for resolver in field(settings, "resolvers").and_then(Value::as_array).into_iter().flatten() {
                        count += count_tls(field(resolver, "tlsconfig"));
                    }
                }
            }
        }
        let network = field(stream, "method").filter(|value| !value.is_null()).or_else(|| field(stream, "network"));
        if network.and_then(Value::as_str).is_some_and(|value| matches!(value.to_ascii_lowercase().as_str(), "xhttp" | "splithttp"))
            && let Some(xhttp) = field(stream, "xhttpsettings").filter(|value| !value.is_null()).or_else(|| field(stream, "splithttpsettings"))
            && !is(xhttp, "mode", "stream-one")
            && let Some(download) = field(field(xhttp, "extra").unwrap_or(xhttp), "downloadsettings")
        {
            count += count_stream(download);
        }
        count
    }

    field(outbound, "streamsettings").map_or(0, count_stream)
}

/// Returns the nodes and a warning per outbound that could not be converted.
pub fn parse(doc: &Value) -> (Vec<Node>, Vec<String>) {
    let configs: Vec<&Value> = match doc {
        Value::Array(a) => a.iter().collect(),
        d => vec![d],
    };
    let mut nodes = Vec::new();
    let mut warnings = Vec::new();
    for config in configs {
        let remarks = s(config, "remarks");
        // What Kova's own settings do instead, said once per config rather than dropped
        // silently: the provider's fragment (Anti-DPI) and mux.
        let label = remarks.clone().unwrap_or_else(|| "a server".into());
        let outbounds = config.get("outbounds").and_then(Value::as_array).cloned().unwrap_or_default();
        if outbounds.iter().any(|o| o.get("settings").and_then(|s| s.get("fragment")).is_some()) {
            warnings.push(format!("{label}: the provider's fragment setting isn't used; Settings → Anti-DPI does the same"));
        }
        let mut proxies = Vec::new();
        for mut outbound in outbounds {
            if spell_outbound(&mut outbound).is_none() {
                warnings.push(format!("{label}: an outbound that gives a setting twice, spelled differently, was skipped"));
            } else if !is_utility(&outbound) {
                proxies.push(outbound);
            }
        }
        for o in &proxies {
            let tag = s(o, "tag").unwrap_or_else(|| "proxy".into());
            if let Some(via) = o.get("streamSettings").and_then(|st| st.get("sockopt")).and_then(|so| s(so, "dialerProxy")) {
                warnings.push(format!("{label}: connects straight to the server, not through {via} as the provider chained it"));
            }
            // One server per config is the usual case: it takes the config's name.
            let name = match (&remarks, proxies.len()) {
                (Some(r), 1) => r.clone(),
                (Some(r), _) => format!("{r} · {tag}"),
                (None, _) => tag,
            };
            match convert(o, name) {
                Ok(n) => nodes.push(n),
                Err(e) => warnings.push(e),
            }
        }
    }
    (nodes, warnings)
}

/// The server entry of an outbound: `settings.vnext[0]` / `settings.servers[0]`, or the
/// flat form newer Xray accepts (`settings.address`, `settings.port`, …).
fn server_entry(settings: &Value) -> Option<&Value> {
    for k in ["vnext", "servers"] {
        if let Some(e) = settings.get(k).and_then(Value::as_array).and_then(|a| a.first()) {
            return Some(e);
        }
    }
    settings.get("address").map(|_| settings)
}

/// Outbounds Kova reads field by field; any other is kept whole for Xray.
const MODELED: &[&str] = &["vless", "vmess", "trojan", "shadowsocks", "socks", "http", "wireguard"];

fn convert(o: &Value, name: String) -> Result<Node, String> {
    let kind = protocol_of(o);
    let label = name.clone();
    let fail = |why: &str| format!("{label}: {why}");
    if !o.is_object() {
        return Err(fail("an outbound that is not a JSON object was skipped"));
    }
    if kind.is_empty() {
        return Err(fail("an outbound without a protocol was skipped"));
    }
    let settings = o.get("settings").cloned().unwrap_or(Value::Null);
    if !kind.is_empty() && !MODELED.contains(&kind.as_str()) {
        // MASQUE and what newer Xray adds: its server, for the list and TUN's exceptions.
        let entry = server_entry(&settings);
        return Ok(Node {
            name,
            server: entry.and_then(|e| s(e, "address")).unwrap_or_default(),
            port: entry.and_then(port).unwrap_or(0),
            protocol: Protocol::XrayOutbound { kind, raw: o.clone() },
            transport: Transport::Tcp,
            tls: None,
            udp: true,
            mux: None,
        });
    }

    if kind == "wireguard" {
        let peer = settings.get("peers").and_then(Value::as_array).and_then(|p| p.first()).ok_or_else(|| fail("WireGuard without a peer"))?;
        let endpoint = s(peer, "endpoint").ok_or_else(|| fail("WireGuard without an endpoint"))?;
        let (host, p) = endpoint.rsplit_once(':').ok_or_else(|| fail("bad WireGuard endpoint"))?;
        // Xray gives a server without `address` these two. Mihomo refuses the whole config.
        let addresses: Vec<String> = match settings.get("address") {
            None | Some(Value::Null) => vec!["10.0.0.1/32".into(), "fd59:7153:2388:b5fd::1/128".into()],
            Some(a) => a.as_array().into_iter().flatten().filter_map(Value::as_str).map(String::from).collect(),
        };
        if addresses.is_empty() {
            return Err(fail("WireGuard without a local address"));
        }
        let reserved = settings.get("reserved").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_u64().map(|x| x as u8)).collect()).unwrap_or_default();
        return Ok(Node {
            name,
            server: host.trim_matches(['[', ']']).to_string(),
            port: p.parse().map_err(|_| fail("bad WireGuard port"))?,
            protocol: Protocol::Wireguard {
                private_key: s(&settings, "secretKey").ok_or_else(|| fail("WireGuard without a key"))?,
                public_key: s(peer, "publicKey").ok_or_else(|| fail("WireGuard without the peer's key"))?,
                pre_shared_key: s(peer, "preSharedKey"),
                addresses,
                mtu: settings.get("mtu").and_then(Value::as_u64).map(|m| m as u16),
                reserved,
            },
            transport: Transport::Tcp,
            tls: None,
            udp: true,
            mux: None,
        });
    }

    let entry = server_entry(&settings).ok_or_else(|| fail(&format!("{kind} outbound without a server")))?;
    let server = s(entry, "address").ok_or_else(|| fail("no server address"))?;
    let port = port(entry).ok_or_else(|| fail("no server port"))?;
    let user = entry.get("users").and_then(Value::as_array).and_then(|u| u.first()).unwrap_or(entry);
    let protocol = match kind.as_str() {
        "vless" => Protocol::Vless {
            uuid: s(user, "id").ok_or_else(|| fail("VLESS without an id"))?,
            flow: s(user, "flow"),
            encryption: s(user, "encryption").filter(|e| e != "none"),
        },
        "vmess" => Protocol::Vmess {
            uuid: s(user, "id").ok_or_else(|| fail("VMess without an id"))?,
            alter_id: user.get("alterId").and_then(Value::as_u64).unwrap_or(0) as u16,
            cipher: s(user, "security").unwrap_or_else(|| "auto".into()),
        },
        "trojan" => Protocol::Trojan { password: s(entry, "password").ok_or_else(|| fail("Trojan without a password"))? },
        "shadowsocks" => Protocol::Shadowsocks {
            method: s(entry, "method").ok_or_else(|| fail("Shadowsocks without a method"))?,
            password: s(entry, "password").ok_or_else(|| fail("Shadowsocks without a password"))?,
            plugin: None,
        },
        "socks" => Protocol::Socks { username: s(user, "user"), password: s(user, "pass") },
        "http" => Protocol::Http { username: s(user, "user"), password: s(user, "pass") },
        other => return Err(fail(&format!("{other} outbounds are not supported"))),
    };

    let stream = o.get("streamSettings").cloned().unwrap_or(Value::Null);
    let network = s(&stream, "network").unwrap_or_else(|| "tcp".into());
    let host_of = |v: &Value| s(v, "host").or_else(|| v.get("headers").and_then(|h| s(h, "Host")));
    let transport = match network.as_str() {
        "tcp" | "raw" => {
            let header = stream.get("tcpSettings").or_else(|| stream.get("rawSettings")).and_then(|t| t.get("header"));
            if header.and_then(|h| s(h, "type")).is_some_and(|t| t != "none") {
                return Err(fail("TCP with an HTTP header disguise is not supported"));
            }
            Transport::Tcp
        }
        "ws" => {
            let w = stream.get("wsSettings").cloned().unwrap_or(Value::Null);
            Transport::Ws { path: s(&w, "path").unwrap_or_else(|| "/".into()), host: host_of(&w) }
        }
        "grpc" => {
            let g = stream.get("grpcSettings").cloned().unwrap_or(Value::Null);
            Transport::Grpc { service_name: s(&g, "serviceName").unwrap_or_default() }
        }
        "httpupgrade" => {
            let h = stream.get("httpupgradeSettings").cloned().unwrap_or(Value::Null);
            Transport::HttpUpgrade { path: s(&h, "path").unwrap_or_else(|| "/".into()), host: host_of(&h) }
        }
        "xhttp" | "splithttp" => {
            let x = stream.get("xhttpSettings").or_else(|| stream.get("splithttpSettings")).cloned().unwrap_or(Value::Null);
            // Xray reads the extended settings inline when the extra object is absent.
            let extra = x.get("extra").cloned().or_else(|| {
                let mut inline = x.as_object()?.clone();
                inline.retain(|key, _| !matches!(key.as_str(), "path" | "host" | "mode"));
                (!inline.is_empty()).then_some(Value::Object(inline))
            });
            Transport::Xhttp { path: s(&x, "path").unwrap_or_else(|| "/".into()), host: s(&x, "host"), mode: s(&x, "mode"), extra }
        }
        "h2" | "http" => {
            let h = stream.get("httpSettings").cloned().unwrap_or(Value::Null);
            let host = h.get("host").and_then(Value::as_array).and_then(|a| a.first()).and_then(|v| v.as_str()).map(String::from);
            Transport::H2 { path: s(&h, "path").unwrap_or_else(|| "/".into()), host }
        }
        other => return Err(fail(&format!("the {other} transport is not supported"))),
    };

    let alpn = |t: &Value| t.get("alpn").and_then(Value::as_array).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let source_tls = field(&stream, "tlssettings").unwrap_or(&Value::Null);
    let tls = match s(&stream, "security").as_deref() {
        Some("tls") => {
            Some(Tls {
                sni: s(source_tls, "serverName"),
                alpn: alpn(source_tls),
                fingerprint: s(source_tls, "fingerprint"),
                insecure: field(source_tls, "allowinsecure").and_then(Value::as_bool).unwrap_or(false),
                reality: None,
                // What Xray 26 has instead of `allowInsecure` for a server with its own certificate.
                pin: s(source_tls, "pinnedPeerCertSha256").and_then(|p| crate::links::normalise_pin(&p)),
                ech: s(source_tls, "echConfigList").and_then(|e| Ech::from_xray(&e)),
            })
        }
        Some("reality") => {
            let r = stream.get("realitySettings").cloned().unwrap_or(Value::Null);
            // Newer Xray calls the public key `password`.
            let public_key = s(&r, "publicKey").or_else(|| s(&r, "password")).ok_or_else(|| fail("Reality without a public key"))?;
            Some(Tls {
                sni: s(&r, "serverName"),
                alpn: Vec::new(),
                fingerprint: s(&r, "fingerprint"),
                insecure: false,
                reality: Some(Reality { public_key, short_id: s(&r, "shortId"), spider_x: s(&r, "spiderX") }),
                pin: None,
                ech: None,
            })
        }
        _ => None,
    };

    // Xray's own mux: kept, so such a node runs on Xray (see `compat`).
    let mux = o.get("mux").filter(|m| m.get("enabled").and_then(Value::as_bool) == Some(true)).map(|m| {
        let n = |k: &str| m.get(k).and_then(Value::as_i64).and_then(|v| i32::try_from(v).ok());
        Mux::Xray { concurrency: n("concurrency"), xudp_concurrency: n("xudpConcurrency"), xudp_proxy_udp443: s(m, "xudpProxyUDP443") }
    });
    let mut node = Node { name, server, port, protocol, transport, tls, udp: true, mux };
    // Keep Kova's typed protocol, transport and TLS settings when building the outbound.
    // Only the inline certificate set and its system-root policy need native Xray fields.
    if node.tls.as_ref().is_some_and(|tls| !tls.insecure && tls.reality.is_none())
        && let Some(certs) = field(source_tls, "certificates").and_then(Value::as_array)
    {
        let inline: Vec<Value> = certs.iter().filter(|cert| inline_certificate_count(cert) != 0).cloned().collect();
        if !inline.is_empty()
            && let Some(mut raw) = crate::gen_xray::outbound(&node)
        {
            let tls = &mut raw["streamSettings"]["tlsSettings"];
            tls["certificates"] = inline.into();
            if let Some(disable_system_root) = field(source_tls, "disablesystemroot").and_then(Value::as_bool) {
                tls["disableSystemRoot"] = disable_system_root.into();
            }
            node.protocol = Protocol::XrayOutbound { kind, raw };
        }
    }
    Ok(node)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn declining_inline_certificates_keeps_xray_servers_and_other_tls_settings() {
        let doc = json!([{
            "outbounds": [{
                "tag": "Compatible",
                "protocol": "trojan",
                "settings": { "address": "example.com", "port": 443, "password": "test" },
                "streamSettings": {
                    "network": "xhttp",
                    "security": "tls",
                    "tlsSettings": {
                        "disableSystemRoot": true,
                        "serverName": "example.com",
                        "certificates": [
                            {"usage": "verify", "certificate": ["root 1"]},
                            {"certificate": ["client cert"], "key": ["client key"]}
                        ]
                    },
                    "xhttpSettings": { "path": "/test", "extra": {
                        "downloadSettings": { "security": "tls", "TlsSettings": {
                            "Certificates": [{"Usage": "Verify", "Certificate": ["root 2"]}],
                            "serverName": "download.example.com"
                        } }
                    }}
                }
            }]
        }]);
        let raw = doc.to_string();
        let (count, stripped) = without_certificate_authorities(&raw).unwrap();
        assert_eq!(count, 3);
        assert!(without_certificate_authorities(&stripped).is_none());
        let stripped: Value = serde_json::from_str(&stripped).unwrap();
        let stream = &stripped[0]["outbounds"][0]["streamSettings"];
        let tls = &stream["tlsSettings"];
        assert!(tls.get("disableSystemRoot").is_none());
        assert_eq!(tls["serverName"], "example.com");
        assert!(tls.get("certificates").is_none());
        assert_eq!(stream["xhttpSettings"]["extra"]["downloadSettings"]["TlsSettings"]["serverName"], "download.example.com");
        let (nodes, warnings) = parse(&stripped);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(nodes[0].name, "Compatible");
    }

    /// What a Remnawave panel sends for the xray-json format: one config per server.
    fn panel() -> Value {
        json!([
            {
                "remarks": "🇳🇱 Amsterdam",
                "outbounds": [
                    { "tag": "proxy", "protocol": "vless",
                      "settings": { "vnext": [{ "address": "203.0.113.1", "port": 443, "users": [{ "id": "b831381d-6324-4d53-ad4f-8cda48b30811", "flow": "xtls-rprx-vision", "encryption": "none" }] }] },
                      "streamSettings": { "network": "tcp", "security": "reality",
                                          "realitySettings": { "serverName": "www.example.com", "fingerprint": "firefox", "publicKey": "PUB", "shortId": "0123abcd" } } },
                    { "tag": "direct", "protocol": "freedom" },
                    { "tag": "block", "protocol": "blackhole" }
                ]
            },
            {
                "remarks": "🇳🇱 Amsterdam XHTTP",
                "outbounds": [
                    { "tag": "proxy", "protocol": "vless",
                      "settings": { "address": "203.0.113.1", "port": 8443, "id": "b831381d-6324-4d53-ad4f-8cda48b30811" },
                      "streamSettings": { "network": "xhttp", "security": "reality",
                                          "xhttpSettings": { "path": "/xh", "mode": "auto" },
                                          "realitySettings": { "serverName": "cdn.example.com", "password": "PUB2", "shortId": "4246" } } },
                    { "tag": "direct", "protocol": "freedom" }
                ]
            },
            {
                "remarks": "Old header",
                "outbounds": [{ "tag": "proxy", "protocol": "vmess",
                                "settings": { "vnext": [{ "address": "a.example", "port": 80, "users": [{ "id": "x" }] }] },
                                "streamSettings": { "network": "tcp", "tcpSettings": { "header": { "type": "http" } } } }]
            }
        ])
    }

    #[test]
    fn panel_configs_become_nodes() {
        assert!(looks_like(&panel()));
        let (nodes, warnings) = parse(&panel());
        assert_eq!(nodes.len(), 2, "{warnings:?}");
        assert_eq!(warnings.len(), 1, "the HTTP header disguise is reported, not dropped silently");

        let a = &nodes[0];
        assert_eq!((a.name.as_str(), a.server.as_str(), a.port), ("🇳🇱 Amsterdam", "203.0.113.1", 443));
        assert!(matches!(&a.protocol, Protocol::Vless { flow: Some(f), encryption: None, .. } if f == "xtls-rprx-vision"));
        let tls = a.tls.as_ref().unwrap();
        assert_eq!((tls.sni.as_deref(), tls.fingerprint.as_deref()), (Some("www.example.com"), Some("firefox")));
        assert_eq!(tls.reality.as_ref().unwrap().short_id.as_deref(), Some("0123abcd"));

        let x = &nodes[1];
        assert!(matches!(&x.transport, Transport::Xhttp { path, mode: Some(m), .. } if path == "/xh" && m == "auto"));
        assert_eq!(x.tls.as_ref().unwrap().reality.as_ref().unwrap().public_key, "PUB2", "the newer `password` name");
    }

    #[test]
    fn provider_settings_kova_does_not_use_are_reported() {
        let doc = json!([{
            "remarks": "Chained",
            "outbounds": [
                { "tag": "proxy", "protocol": "trojan", "mux": { "enabled": true },
                  "settings": { "servers": [{ "address": "203.0.113.5", "port": 443, "password": "x" }] },
                  "streamSettings": { "network": "tcp", "security": "tls", "sockopt": { "dialerProxy": "frag" } } },
                { "tag": "frag", "protocol": "freedom", "settings": { "fragment": { "packets": "tlshello" } } }
            ]
        }]);
        let (nodes, warnings) = parse(&doc);
        assert_eq!(nodes.len(), 1);
        assert_eq!(warnings.len(), 2, "fragment and the chain: {warnings:?}");
        assert!(matches!(nodes[0].mux, Some(Mux::Xray { .. })), "mux is kept now");
    }

    /// Mux and ECH reach the core they belong to, and a node with Xray's mux runs on Xray.
    #[test]
    fn mux_and_ech_are_kept() {
        let doc = json!({ "remarks": "Muxed", "outbounds": [{ "tag": "proxy", "protocol": "vless", "mux": { "enabled": true, "concurrency": 4, "xudpConcurrency": 8 },
            "settings": { "vnext": [{ "address": "203.0.113.7", "port": 443, "users": [{ "id": "b831381d-6324-4d53-ad4f-8cda48b30811", "encryption": "none" }] }] },
            "streamSettings": { "network": "ws", "security": "tls", "wsSettings": { "path": "/w" }, "tlsSettings": { "serverName": "cdn.example", "echConfigList": "https://1.1.1.1/dns-query" } } }] });
        let (nodes, _) = parse(&doc);
        let n = &nodes[0];
        let x = crate::gen_xray::outbound(n).unwrap();
        assert_eq!(x["mux"], json!({ "enabled": true, "concurrency": 4, "xudpConcurrency": 8 }));
        assert_eq!(x["streamSettings"]["tlsSettings"]["echConfigList"], "https://1.1.1.1/dns-query");
        assert!(!crate::compat::supports(crate::CoreKind::Mihomo, n), "Xray's mux is Xray's");
        assert!(crate::compat::supports(crate::CoreKind::Xray, n));
        // sing-mux and ECH keys from a Clash profile go the other way.
        let clash = json!({ "name": "S", "type": "trojan", "server": "a.example", "port": 443, "password": "x",
            "smux": { "enabled": true, "protocol": "h2mux", "max-connections": 4, "padding": true },
            "ech-opts": { "enable": true, "config": "AEX+DQBB" } });
        let s = crate::clash::from_clash(&clash).unwrap();
        assert!(matches!(&s.mux, Some(Mux::Sing { protocol: Some(p), max_connections: Some(4), padding: true, .. }) if p == "h2mux"));
        let back = crate::clash::to_clash(&s);
        assert_eq!(back["smux"]["protocol"], "h2mux");
        assert_eq!(back["ech-opts"], json!({ "enable": true, "config": "AEX+DQBB" }));
        assert!(!crate::compat::supports(crate::CoreKind::Xray, &s), "sing-mux is Mihomo's");
        let link = crate::links::parse_link(&crate::links::to_link(n).unwrap()).unwrap();
        assert_eq!(link.tls.unwrap().ech.unwrap().query.as_deref(), Some("https://1.1.1.1/dns-query"), "ECH survives a share link");
    }

    #[test]
    fn outbounds_that_are_not_objects_or_have_no_protocol_are_reported() {
        let doc = json!({ "remarks": "Odd", "outbounds": [
            "just text",
            { "tag": "nameless", "settings": { "address": "203.0.113.1", "port": 443 } },
            { "tag": "ok", "protocol": "trojan", "settings": { "servers": [{ "address": "203.0.113.9", "port": 443, "password": "pw" }] } }
        ] });
        let (nodes, warnings) = parse(&doc);
        assert_eq!(nodes.len(), 1);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("not a JSON object")), "{warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("without a protocol")), "{warnings:?}");
    }

    #[test]
    fn mixed_case_outbound_settings_keep_the_node_and_transport() {
        let raw = json!({
            "Tag": "Example",
            "Protocol": "MASQUE",
            "settings": { "address": "example.org", "port": 443 },
            "StreamSettings": { "Sockopt": { "tcpFastOpen": true } },
        });
        let config = json!({ "outbounds": [raw, { "tag": "direct", "protocol": "direct" }] });
        assert!(looks_like(&config));
        let (nodes, warnings) = parse(&config);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(nodes.len(), 1);
        let outbound = crate::gen_xray::outbound(&nodes[0]).unwrap();
        assert_eq!(outbound["tag"], "Example");
        assert_eq!(outbound["settings"]["address"], "example.org");
        assert_eq!(outbound["streamSettings"]["sockopt"]["tcpFastOpen"], true);
    }

    /// Xray takes a protocol in any case, and `direct` and `block` for `freedom` and
    /// `blackhole`: none of these is a server.
    #[test]
    fn no_name_of_a_utility_outbound_becomes_a_server() {
        let outbounds: Vec<Value> = ["freedom", "Freedom", "direct", "DIRECT", "block", "BlackHole", "DNS", "Loopback"].iter().map(|p| json!({ "tag": p, "protocol": p })).collect();
        let (nodes, warnings) = parse(&json!({ "outbounds": outbounds }));
        assert!(nodes.is_empty() && warnings.is_empty(), "{nodes:?} {warnings:?}");
        // A modeled protocol in capitals is rebuilt like any other, not passed on whole.
        let (nodes, _) = parse(&json!({ "outbounds": [{ "protocol": "TROJAN", "sendThrough": "192.0.2.1", "settings": { "servers": [{ "address": "203.0.113.9", "port": 443, "password": "pw" }] } }] }));
        assert!(matches!(nodes[0].protocol, Protocol::Trojan { .. }), "{nodes:?}");
        assert!(crate::gen_xray::outbound(&nodes[0]).unwrap().get("sendThrough").is_none());
    }

    /// Xray reads `Tag` or `streamsettings` like the keys Kova sets, and the later one
    /// counts: an outbound kept whole has them written the one way.
    #[test]
    fn a_raw_outbound_cannot_outspell_kovas_settings() {
        let raw = json!({ "Tag": "direct", "protocol": "masque", "StreamSettings": { "soc\u{212a}opt": { "DialerProxy": "elsewhere", "tcpFastOpen": true } }, "settings": { "address": "203.0.113.1", "port": 443 } });
        let (nodes, warnings) = parse(&json!({ "remarks": "M", "outbounds": [raw] }));
        assert_eq!(nodes.len(), 1, "{warnings:?}");
        let o = crate::RuntimeOptions { anti_dpi: true, anti_dpi_port: Some(17100), ..Default::default() };
        let full: Value = serde_json::from_str(&crate::gen_xray::full(&nodes, &crate::gen_xray::Selection::Auto, &o)).unwrap();
        let sidecar: Value = serde_json::from_str(&crate::gen_xray::sidecar(&[(&nodes[0], 17001)], &o)).unwrap();
        for (doc, tag) in [(full, crate::gen_xray::node_tag("M")), (sidecar, "M".to_string())] {
            let out = &doc["outbounds"][0];
            let mut keys: Vec<&str> = out.as_object().unwrap().keys().map(String::as_str).collect();
            keys.sort_unstable();
            assert_eq!(keys, ["protocol", "settings", "streamSettings", "tag"], "{out}");
            assert_eq!(out["tag"], tag);
            assert_eq!(out["streamSettings"], json!({ "sockopt": { "tcpFastOpen": true, "dialerProxy": crate::gen_xray::ANTI_DPI_TAG } }));
        }
        for twice in [
            json!({ "protocol": "masque", "tag": "a", "TAG": "direct" }),
            json!({ "protocol": "masque", "Protocol": "freedom" }),
            json!({ "protocol": "masque", "streamSettings": {}, "\u{17f}treamSettings": {} }),
            json!({ "protocol": "masque", "streamSettings": { "sockopt": {}, "SockOpt": {} } }),
            json!({ "protocol": "masque", "streamSettings": { "sockopt": { "dialerProxy": "a", "dialerproxy": "b" } } }),
        ] {
            let (nodes, warnings) = parse(&json!({ "outbounds": [twice] }));
            assert!(nodes.is_empty() && warnings.iter().any(|w| w.contains("twice")), "{twice}: {warnings:?}");
        }
    }

    #[test]
    fn sing_box_json_is_not_mistaken_for_xray() {
        assert!(!looks_like(&json!({ "outbounds": [{ "type": "vless", "tag": "a", "server": "x", "server_port": 443 }] })));
    }

    /// Xray 26 configs pin a server's own certificate instead of turning checks off; the
    /// pin reaches both cores and survives a share link.
    #[test]
    fn a_pinned_certificate_is_kept() {
        let pin = "E8:E2:D3:87:FD:BF:FE:B3:8E:9C:90:65:CF:30:A9:7E:E2:3C:0E:3D:32:EE:6F:78:FF:AE:40:96:6B:EF:CC:C9";
        let doc = json!({ "remarks": "Own cert", "outbounds": [{ "tag": "proxy", "protocol": "trojan",
            "settings": { "servers": [{ "address": "203.0.113.9", "port": 443, "password": "pw" }] },
            "streamSettings": { "network": "tcp", "security": "tls", "tlsSettings": { "serverName": "own.example", "pinnedPeerCertSha256": pin } } }] });
        let (nodes, _) = parse(&doc);
        let hex = "e8e2d387fdbffeb38e9c9065cf30a97ee23c0e3d32ee6f78ffae40966befccc9";
        assert_eq!(nodes[0].tls.as_ref().unwrap().pin.as_deref(), Some(hex));
        let x = crate::gen_xray::outbound(&nodes[0]).unwrap();
        assert_eq!(x["streamSettings"]["tlsSettings"]["pinnedPeerCertSha256"], hex);
        assert_eq!(crate::clash::to_clash(&nodes[0])["fingerprint"], hex);
        let again = crate::links::parse_link(&crate::links::to_link(&nodes[0]).unwrap()).unwrap();
        assert_eq!(again.tls.unwrap().pin.as_deref(), Some(hex));
        assert_eq!(crate::links::normalise_pin("nothing, 12"), None);
    }
}

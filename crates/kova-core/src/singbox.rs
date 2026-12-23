//! sing-box JSON `outbounds` -> [`Node`]. Group and utility outbounds are skipped.

use serde_json::Value;

use crate::model::*;

fn s(v: &Value, k: &str) -> Option<String> {
    match v.get(k)? {
        Value::String(x) if !x.is_empty() => Some(x.clone()),
        Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

fn strings(v: &Value, k: &str) -> Vec<String> {
    match v.get(k) {
        Some(Value::Array(a)) => a.iter().filter_map(Value::as_str).filter(|s| !s.is_empty()).map(String::from).collect(),
        Some(Value::String(s)) if !s.is_empty() => vec![s.clone()],
        _ => Vec::new(),
    }
}

const SKIP: &[&str] = &["selector", "urltest", "direct", "block", "dns"];

/// Returns the nodes and a warning per outbound that could not be converted.
pub fn parse_outbounds(doc: &Value) -> (Vec<Node>, Vec<String>) {
    let mut nodes = Vec::new();
    let mut warnings = Vec::new();
    for o in doc.get("outbounds").and_then(Value::as_array).into_iter().flatten() {
        let kind = s(o, "type").unwrap_or_default();
        if SKIP.contains(&kind.as_str()) {
            continue;
        }
        match convert(o, &kind) {
            Ok(n) => nodes.push(n),
            Err(e) => warnings.push(e),
        }
    }
    (nodes, warnings)
}

fn tls(o: &Value, always: bool) -> Option<Tls> {
    let t = o.get("tls");
    let enabled = t.and_then(|t| t.get("enabled")).and_then(Value::as_bool).unwrap_or(false);
    if !(always || enabled) {
        return None;
    }
    let t = t.cloned().unwrap_or(Value::Null);
    let reality = t.get("reality").filter(|r| r.get("enabled").and_then(Value::as_bool).unwrap_or(false)).map(|r| Reality {
        public_key: s(r, "public_key").unwrap_or_default(),
        short_id: s(r, "short_id"),
        spider_x: None,
    });
    Some(Tls {
        sni: s(&t, "server_name"),
        alpn: strings(&t, "alpn"),
        fingerprint: t.get("utls").and_then(|u| s(u, "fingerprint")),
        insecure: t.get("insecure").and_then(Value::as_bool).unwrap_or(false),
        reality,
        pin: None,
        // The keys as PEM lines; Mihomo and Xray take the base64 inside.
        ech: t.get("ech").filter(|e| e.get("enabled").and_then(Value::as_bool).unwrap_or(false)).map(|e| Ech {
            config: e.get("config").and_then(Value::as_array).map(|lines| lines.iter().filter_map(Value::as_str).filter(|l| !l.starts_with("-----")).collect::<String>()).filter(|c| !c.is_empty()),
            query: None,
        }),
    })
}

/// An outbound's `multiplex`, when it is on.
fn multiplex(o: &Value) -> Option<Mux> {
    let m = o.get("multiplex").filter(|m| m.get("enabled").and_then(Value::as_bool).unwrap_or(false))?;
    let n = |k: &str| m.get(k).and_then(Value::as_u64).and_then(|v| u32::try_from(v).ok());
    Some(Mux::Sing { protocol: s(m, "protocol"), max_connections: n("max_connections"), min_streams: n("min_streams"), max_streams: n("max_streams"), padding: m.get("padding").and_then(Value::as_bool).unwrap_or(false) })
}

fn transport(o: &Value, name: &str) -> Result<Transport, String> {
    let Some(t) = o.get("transport") else { return Ok(Transport::Tcp) };
    let host = t.get("headers").and_then(|h| strings(h, "Host").into_iter().next()).or_else(|| strings(t, "host").into_iter().next());
    let path = s(t, "path").unwrap_or_else(|| "/".into());
    Ok(match s(t, "type").as_deref() {
        Some("ws") => Transport::Ws { path, host },
        Some("grpc") => Transport::Grpc { service_name: s(t, "service_name").unwrap_or_default() },
        Some("http") => Transport::H2 { path, host },
        Some("httpupgrade") => Transport::HttpUpgrade { path, host },
        Some("tcp") | None => Transport::Tcp,
        _ => return Err(format!("{name}: unsupported sing-box transport")),
    })
}

fn convert(o: &Value, kind: &str) -> Result<Node, String> {
    let name = s(o, "tag").unwrap_or_else(|| kind.to_string());
    let need = |k: &str| s(o, k).ok_or_else(|| format!("{name}: missing `{k}`"));
    let server = need("server")?;
    let ranges = (kind == "hysteria2").then(|| strings(o, "server_ports").join(",").replace(':', "-")).filter(|r| !r.is_empty());
    let port: u16 = s(o, "server_port").and_then(|p| p.parse().ok())
        .or_else(|| ranges.as_deref()?.split(['-', ',']).next()?.parse().ok())
        .ok_or_else(|| format!("{name}: missing port"))?;
    let (protocol, tr, tl) = match kind {
        "vless" => (Protocol::Vless { uuid: need("uuid")?, flow: s(o, "flow"), encryption: None }, transport(o, &name)?, tls(o, false)),
        "vmess" => (
            Protocol::Vmess {
                uuid: need("uuid")?,
                alter_id: s(o, "alter_id").and_then(|a| a.parse().ok()).unwrap_or(0),
                cipher: s(o, "security").unwrap_or_else(|| "auto".into()),
            },
            transport(o, &name)?,
            tls(o, false),
        ),
        "trojan" => (Protocol::Trojan { password: need("password")? }, transport(o, &name)?, tls(o, false)),
        "shadowsocks" => {
            let plugin = s(o, "plugin").and_then(|p| {
                let opts = s(o, "plugin_opts").unwrap_or_default();
                crate::links::parse_sip003_plugin(&format!("{p};{opts}"))
            });
            (Protocol::Shadowsocks { method: need("method")?, password: need("password")?, plugin }, Transport::Tcp, None)
        }
        "hysteria2" => (
            Protocol::Hysteria2 {
                password: need("password")?,
                obfs: o.get("obfs").and_then(|x| s(x, "type")),
                obfs_password: o.get("obfs").and_then(|x| s(x, "password")),
                ports: ranges,
                up_mbps: s(o, "up_mbps").and_then(|x| x.parse().ok()),
                down_mbps: s(o, "down_mbps").and_then(|x| x.parse().ok()),
            },
            Transport::Tcp,
            tls(o, true),
        ),
        "tuic" => (
            Protocol::Tuic {
                uuid: need("uuid")?,
                password: s(o, "password").unwrap_or_default(),
                congestion_control: s(o, "congestion_control"),
                udp_relay_mode: s(o, "udp_relay_mode"),
            },
            Transport::Tcp,
            tls(o, true),
        ),
        "anytls" => (Protocol::Anytls { password: need("password")? }, Transport::Tcp, tls(o, true)),
        "wireguard" => (
            Protocol::Wireguard {
                private_key: need("private_key")?,
                public_key: need("peer_public_key")?,
                pre_shared_key: s(o, "pre_shared_key"),
                addresses: {
                    let addresses = strings(o, "local_address");
                    if addresses.is_empty() {
                        return Err(format!("{name}: missing local address"));
                    }
                    addresses
                },
                mtu: s(o, "mtu").and_then(|m| m.parse().ok()),
                reserved: o.get("reserved").and_then(Value::as_array).map(|a| a.iter().filter_map(|x| x.as_u64().map(|v| v as u8)).collect()).unwrap_or_default(),
            },
            Transport::Tcp,
            None,
        ),
        "socks" => (Protocol::Socks { username: s(o, "username"), password: s(o, "password") }, Transport::Tcp, None),
        "http" => (Protocol::Http { username: s(o, "username"), password: s(o, "password") }, Transport::Tcp, tls(o, false)),
        other => return Err(format!("{name}: sing-box type `{other}` is not supported")),
    };
    Ok(Node { name, server, port, protocol, transport: tr, tls: tl, udp: true, mux: multiplex(o) })
}

//! Core-neutral description of a proxy node.
//!
//! Every importer (share links, Clash YAML, sing-box JSON) produces [`Node`]s and every
//! generator (Mihomo, Xray) consumes them, so this is the one place that has to know
//! about all protocols.

use indexmap::IndexMap;
use serde::{Deserialize, Serialize};

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Node {
    pub name: String,
    pub server: String,
    pub port: u16,
    #[serde(flatten)]
    pub protocol: Protocol,
    #[serde(default, skip_serializing_if = "Transport::is_tcp")]
    pub transport: Transport,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tls: Option<Tls>,
    #[serde(default = "yes")]
    pub udp: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mux: Option<Mux>,
}

/// Several connections over one, as the provider set it. Xray's kind and sing-mux are
/// different protocols on the server too, so each runs only on its own core (see
/// `compat`): a node with Xray's runs on Xray, one with sing-mux on Mihomo.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum Mux {
    /// Xray's Mux.Cool (`mux` on an outbound).
    Xray {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        concurrency: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        xudp_concurrency: Option<i32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        xudp_proxy_udp443: Option<String>,
    },
    /// sing-mux: Mihomo's `smux`, sing-box's `multiplex`.
    Sing {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        protocol: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_connections: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        min_streams: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_streams: Option<u32>,
        #[serde(default)]
        padding: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Protocol {
    Vless {
        uuid: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        flow: Option<String>,
        /// VLESS encryption. `None` or `"none"` for classic VLESS.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        encryption: Option<String>,
    },
    Vmess {
        uuid: String,
        #[serde(default)]
        alter_id: u16,
        #[serde(default = "default_vmess_cipher")]
        cipher: String,
    },
    Trojan {
        password: String,
    },
    Shadowsocks {
        method: String,
        password: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plugin: Option<SsPlugin>,
    },
    Hysteria2 {
        password: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        obfs: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        obfs_password: Option<String>,
        /// Port-hopping range such as `"20000-30000"`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        ports: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        up_mbps: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        down_mbps: Option<u32>,
    },
    Tuic {
        uuid: String,
        password: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        congestion_control: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        udp_relay_mode: Option<String>,
    },
    Wireguard {
        private_key: String,
        public_key: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pre_shared_key: Option<String>,
        /// Interface addresses with prefix, e.g. `10.0.0.2/32`, `fd00::2/128`.
        #[serde(default)]
        addresses: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mtu: Option<u16>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        reserved: Vec<u8>,
    },
    Anytls {
        password: String,
    },
    Socks {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    Http {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        username: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        password: Option<String>,
    },
    /// NaiveProxy: HTTP/2 CONNECT over TLS with padding. Run by the Shoes core.
    Naive {
        username: String,
        password: String,
        #[serde(default = "yes")]
        padding: bool,
    },
    /// A Clash proxy type we don't model (ssr, snell, mieru, ...). Kept verbatim so
    /// Mihomo can still run it.
    Other {
        kind: String,
        raw: serde_json::Value,
    },
    /// An Xray outbound Kova keeps whole, from Xray JSON or a MASQUE link.
    #[serde(rename = "xray-outbound")]
    XrayOutbound {
        kind: String,
        raw: serde_json::Value,
    },
}

fn default_vmess_cipher() -> String {
    "auto".into()
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SsPlugin {
    /// Clash plugin name: `obfs`, `v2ray-plugin`, `shadow-tls`, `restls`, ...
    pub name: String,
    #[serde(default)]
    pub opts: IndexMap<String, serde_json::Value>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(tag = "network", rename_all = "lowercase")]
pub enum Transport {
    #[default]
    Tcp,
    Ws {
        #[serde(default)]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    Grpc {
        #[serde(default)]
        service_name: String,
    },
    H2 {
        #[serde(default)]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    #[serde(rename = "httpupgrade")]
    HttpUpgrade {
        #[serde(default)]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
    },
    Xhttp {
        #[serde(default)]
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode: Option<String>,
        /// Raw `extra` object from the share link, passed through to Xray.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        extra: Option<serde_json::Value>,
    },
}

impl Transport {
    pub fn is_tcp(&self) -> bool {
        matches!(self, Transport::Tcp)
    }

    pub fn label(&self) -> &'static str {
        match self {
            Transport::Tcp => "TCP",
            Transport::Ws { .. } => "WS",
            Transport::Grpc { .. } => "gRPC",
            Transport::H2 { .. } => "H2",
            Transport::HttpUpgrade { .. } => "HTTPUpgrade",
            Transport::Xhttp { .. } => "XHTTP",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Tls {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sni: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alpn: Vec<String>,
    /// uTLS client fingerprint (`chrome`, `firefox`, `safari`, `random`, ...).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fingerprint: Option<String>,
    #[serde(default)]
    pub insecure: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reality: Option<Reality>,
    /// The server certificate's SHA-256 (hex, lower case, `,` between several), trusted
    /// instead of the usual check: Xray's `pinnedPeerCertSha256`, Mihomo's `fingerprint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pin: Option<String>,
    /// Encrypted Client Hello: the server name is hidden from the network too.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ech: Option<Ech>,
}

/// Where the ECH keys come from: given (`config`, base64 ECHConfigList) or looked up in
/// the server name's DNS HTTPS record. `query` is Xray's form of the lookup
/// (`https://1.1.1.1/dns-query`, optionally `name+` in front); Mihomo looks up through
/// its own DNS.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Ech {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub query: Option<String>,
}

impl Ech {
    /// From a value in Xray's `echConfigList` form: a DNS address to look up, or the keys.
    pub fn from_xray(v: &str) -> Option<Ech> {
        let v = v.trim();
        if v.is_empty() {
            None
        } else if v.contains("://") {
            Some(Ech { config: None, query: Some(v.to_string()) })
        } else {
            Some(Ech { config: Some(v.to_string()), query: None })
        }
    }

    /// The value for Xray's `echConfigList`: the keys, or where to look them up.
    pub fn to_xray(&self) -> String {
        self.config.clone().or_else(|| self.query.clone()).unwrap_or_else(|| "https://1.1.1.1/dns-query".into())
    }

    /// The name whose record holds the keys when it isn't the server's own (Xray's
    /// `name+dns` form), for Mihomo's `query-server-name`.
    pub fn query_name(&self) -> Option<&str> {
        self.query.as_deref().and_then(|q| q.split_once('+')).map(|(name, _)| name).filter(|n| !n.contains("://"))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Reality {
    pub public_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spider_x: Option<String>,
}

impl Tls {
    /// The name to check the server's certificate against: the SNI, or the server address
    /// when it is missing or blank. A blank name makes Xray skip the hostname check.
    pub fn server_name(&self, server: &str) -> String {
        self.sni.clone().filter(|s| !s.trim().is_empty()).unwrap_or_else(|| server.to_string())
    }
}

impl Node {
    /// Short protocol name for the UI.
    pub fn protocol_label(&self) -> String {
        match &self.protocol {
            Protocol::Vless { .. } => "VLESS".into(),
            Protocol::Vmess { .. } => "VMess".into(),
            Protocol::Trojan { .. } => "Trojan".into(),
            Protocol::Shadowsocks { .. } => "Shadowsocks".into(),
            Protocol::Hysteria2 { .. } => "Hysteria2".into(),
            Protocol::Tuic { .. } => "TUIC".into(),
            Protocol::Wireguard { .. } => "WireGuard".into(),
            Protocol::Anytls { .. } => "AnyTLS".into(),
            Protocol::Socks { .. } => "SOCKS5".into(),
            Protocol::Naive { .. } => "NaiveProxy".into(),
            Protocol::Http { .. } => "HTTP".into(),
            Protocol::Other { kind, .. } | Protocol::XrayOutbound { kind, .. } => kind.to_uppercase(),
        }
    }

    /// Human description of transport and security, e.g. `"XHTTP · Reality"`.
    pub fn transport_label(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        match &self.protocol {
            Protocol::Hysteria2 { obfs, .. } => {
                parts.push("QUIC".into());
                if let Some(o) = obfs {
                    parts.push(capitalise(o));
                }
            }
            Protocol::Tuic { congestion_control, .. } => {
                parts.push("QUIC".into());
                if let Some(c) = congestion_control {
                    parts.push(c.to_uppercase());
                }
            }
            Protocol::Wireguard { .. } => parts.push("UDP".into()),
            Protocol::XrayOutbound { kind, raw } if kind.eq_ignore_ascii_case("masque") => {
                return crate::xray_json::masque_transport(raw).unwrap_or_default().into();
            }
            Protocol::Other { kind, .. } if kind.eq_ignore_ascii_case("masque") => {
                // Use the same key precedence as the generated Mihomo proxy.
                return match crate::clash::to_clash(self)["network"].as_str() {
                    Some("h2") => "HTTP/2".into(),
                    Some("h3") => "HTTP/3".into(),
                    _ => String::new(),
                };
            }
            Protocol::Other { kind, raw } if kind == "trusttunnel" => {
                let quic = crate::clash::trusttunnel_quic(raw);
                parts.push(if quic { "HTTP/3" } else { "HTTP/2" }.into());
            }
            Protocol::Other { kind, raw } if kind == "mieru" => {
                let udp = raw.get("transport").and_then(serde_json::Value::as_str).is_some_and(|s| s.eq_ignore_ascii_case("UDP"));
                parts.push(if udp { "UDP" } else { "TCP" }.into());
            }
            Protocol::Shadowsocks { method, plugin, .. } => {
                parts.push(method.clone());
                if let Some(p) = plugin {
                    parts.push(p.name.clone());
                }
            }
            _ => {
                if !self.transport.is_tcp() {
                    parts.push(self.transport.label().into());
                }
                if let Some(tls) = &self.tls {
                    parts.push(if tls.reality.is_some() { "Reality".into() } else { "TLS".into() });
                }
                if let Protocol::Vless { flow: Some(f), .. } = &self.protocol
                    && f.contains("vision") {
                        parts.push("Vision".into());
                    }
                if parts.is_empty() {
                    parts.push("TCP".into());
                }
            }
        }
        parts.join(" · ")
    }
}

fn capitalise(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(f) => f.to_uppercase().chain(c).collect(),
        None => String::new(),
    }
}

/// Make node names unique within a list, appending ` 2`, ` 3`, ... to repeats.
/// Cores address nodes by name, so duplicates would silently shadow each other.
pub fn dedupe_names(nodes: &mut [Node]) {
    // Remember the next suffix so repeated bindings across links take linear time.
    let mut used = std::collections::HashMap::<&str, usize>::new();
    for n in nodes.iter_mut() {
        if n.name.trim().is_empty() {
            n.name = format!("{}:{}", n.server, n.port);
        }
        if crate::gen_mihomo::reserved_server_name(&n.name) {
            n.name = crate::links::simple_name(&n.protocol_label(), std::mem::take(&mut n.name));
        }
        if let Some(mut i) = used.get(n.name.as_str()).copied() {
            while used.contains_key(format!("{} {i}", n.name).as_str()) {
                i += 1;
            }
            if let Some(next) = used.get_mut(n.name.as_str()) {
                *next = i + 1;
            }
            n.name = format!("{} {i}", n.name);
        }
        used.insert(&n.name, 2);
    }
}

//! Import MASQUE shares as Xray outbounds. Native Clash entries stay with Mihomo.

use std::{collections::HashMap, net::IpAddr};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use percent_encoding::percent_decode_str;
use serde::Deserialize;
use serde_json::json;

use crate::{Node, links, model::{Protocol, Transport}};

const MAX_LINK_BYTES: usize = 16 * 1024;
const MAX_TOTAL_BYTES: usize = 4 * 1024 * 1024;

fn valid_escapes(s: &str) -> bool {
    s.split('%').skip(1).all(|part| part.as_bytes().get(..2).is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)))
}

fn decode(s: &str) -> Result<String, &'static str> {
    if !valid_escapes(s) {
        return Err("invalid percent escape");
    }
    // Standard Base64 uses literal '+', including in query values.
    let text = percent_decode_str(s).decode_utf8().map_err(|_| "invalid UTF-8")?;
    if text.contains(char::is_control) || text.contains(['\u{2028}', '\u{2029}']) {
        return Err("unexpected control character");
    }
    Ok(text.into_owned())
}

fn endpoint(s: &str) -> Option<(String, u16)> {
    let (host, port) = s.rsplit_once(':')?;
    if port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some((links::simple_host(host)?, port.parse().ok().filter(|&p| p != 0)?))
}

fn http_host(value: &str) -> Option<String> {
    if let Some(host) = links::simple_host(value) {
        return Some(links::host_for_uri(&host));
    }
    let (host, port) = endpoint(value)?;
    Some(format!("{}:{port}", links::host_for_uri(&host)))
}

// Xray parses the decoded path as a URL and expands only these two variables.
fn valid_path(path: &str) -> bool {
    path.starts_with('/') && !path.starts_with("//")
        && !path.contains(['\\', '#']) && !path.contains(char::is_whitespace)
        && valid_escapes(path)
        && !path.replace("{target}", "*").replace("{ipproto}", "*").contains(['{', '}'])
}

fn parameters(query: &str) -> Result<HashMap<String, String>, &'static str> {
    let mut params = HashMap::new();
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').ok_or("malformed query")?;
        let (key, value) = (decode(key)?, decode(value)?);
        match (key.as_str(), value.as_str()) {
            ("type", "masque") | ("security", "tls") | ("alpn", "h2" | "h3") | ("insecure" | "allowInsecure", "0") => {}
            ("sni" | "host" | "path" | "headers" | "publickey" | "address" | "dns", _) => {}
            _ => return Err("unsupported parameter or value"),
        }
        if params.insert(key, value).is_some() {
            return Err("duplicate query parameter");
        }
    }
    Ok(params)
}

// Deserialize the object directly: a generic JSON map would lose duplicate keys.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Headers {
    #[serde(rename = "Authorization")]
    authorization: String,
}

fn basic_header(text: &str) -> Option<String> {
    if !text.trim_start().starts_with('{') {
        return None; // Serde also accepts positional arrays for structs.
    }
    let Headers { authorization } = serde_json::from_str(text).ok()?;
    let credentials = STANDARD.decode(authorization.strip_prefix("Basic ")?).ok()?;
    let credentials = std::str::from_utf8(&credentials).ok()?;
    let (user, password) = credentials.split_once(':')?;
    if credentials.contains(char::is_control) || user.is_empty() || user.contains(char::is_whitespace) || password.trim().is_empty() {
        return None;
    }
    if let Some((local, domain)) = user.split_once('@')
        && (local.is_empty() || links::simple_host(domain).is_none())
    {
        return None;
    }
    Some(authorization)
}

// Accept only the small DER envelopes used for P-256 (id-ecPublicKey + prime256v1).
const EC_P256: &[u8] = b"\x30\x13\x06\x07\x2a\x86\x48\xce\x3d\x02\x01\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";
const CURVE: &[u8] = b"\xa0\x0a\x06\x08\x2a\x86\x48\xce\x3d\x03\x01\x07";

fn der_sequence(input: &[u8]) -> Option<&[u8]> {
    let (length, body) = match input {
        [0x30, n @ 0..=127, body @ ..] | [0x30, 0x81, n @ 128..=255, body @ ..] => (*n, body),
        _ => return None,
    };
    (usize::from(length) == body.len()).then_some(body)
}

fn public_point(input: &[u8]) -> Option<()> {
    // BIT STRING, zero unused bits, uncompressed point with two 32-byte coordinates.
    let point = input.strip_prefix(b"\x03\x42\x00")?;
    if point.len() != 65 || point[0] != 0x04 {
        return None;
    }
    p256::PublicKey::from_sec1_bytes(point).ok().map(|_| ())
}

fn key_bytes(encoded: &str) -> Option<Vec<u8>> {
    if encoded.len() > 204 {
        return None;
    }
    STANDARD.decode(encoded).ok()
}

fn public_key(encoded: &str) -> Option<()> {
    let bytes = key_bytes(encoded)?;
    public_point(der_sequence(&bytes)?.strip_prefix(EC_P256)?)
}

fn private_key(encoded: &str) -> Option<()> {
    let bytes = key_bytes(encoded)?;
    let outer = der_sequence(&bytes)?;
    let pkcs8 = outer.strip_prefix(b"\x02\x01\x00");
    let sec1 = if let Some(wrapper) = pkcs8 {
        let (&len, inner) = wrapper.strip_prefix(EC_P256)?.strip_prefix(b"\x04")?.split_first()?;
        if usize::from(len) != inner.len() || len >= 128 {
            return None;
        }
        der_sequence(inner)?
    } else {
        outer
    };
    let (scalar, mut tail) = sec1.strip_prefix(b"\x02\x01\x01\x04\x20")?.split_at_checked(32)?;
    p256::SecretKey::from_slice(scalar).ok()?;
    // A standalone SEC1 key must name its curve. PKCS#8 supplies it outside.
    if pkcs8.is_none() || tail.starts_with(CURVE) {
        tail = tail.strip_prefix(CURVE)?;
    }
    if !tail.is_empty() {
        public_point(tail.strip_prefix(b"\xa1\x44")?)?;
    }
    Some(())
}

fn warp_addresses(csv: &str) -> Option<Vec<&str>> {
    let mut addresses = Vec::new();
    let mut seen = [false; 2];
    for entry in csv.split(',') {
        let (ip, prefix) = entry.split_once('/').map_or((entry, None), |(ip, bits)| (ip, Some(bits)));
        let v6 = ip.parse::<IpAddr>().ok()?.is_ipv6();
        if std::mem::replace(&mut seen[usize::from(v6)], true) {
            return None;
        }
        if let Some(bits) = prefix {
            let length = bits.parse::<u8>().ok()?;
            if bits != length.to_string() || length > if v6 { 128 } else { 32 } {
                return None;
            }
        }
        addresses.push(entry);
    }
    Some(addresses)
}

pub(crate) fn parse(rest: &str, used: &mut usize) -> Result<Node, &'static str> {
    if rest.len() > MAX_LINK_BYTES {
        return Err("link is too long");
    }
    let (uri, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    if uri.contains(char::is_whitespace) {
        return Err("unescaped whitespace");
    }
    let (authority, query) = uri.split_once('?').ok_or("missing query")?;
    let (key, authority) = authority.split_once('@').unwrap_or(("", authority));
    let key = decode(key)?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    let (server, port) = endpoint(&decode(authority)?).ok_or("invalid server or port")?;
    let params = parameters(query)?;
    let get = |key: &str| params.get(key).map(String::as_str).unwrap_or_default();
    let sni = match get("sni") {
        "" => server.clone(),
        sni => links::simple_host(sni).ok_or("invalid SNI")?,
    };
    let alpn = params.get("alpn").map_or("h3", String::as_str);
    let mut masque = json!({});
    if !get("host").is_empty() {
        masque["host"] = http_host(get("host")).ok_or("invalid HTTP host")?.into();
    }
    let path = get("path");
    if !path.is_empty() {
        if !valid_path(path) {
            return Err("invalid HTTP path");
        }
        masque["path"] = path.into();
    }
    if let Some(headers) = params.get("headers") {
        if !key.is_empty() || params.contains_key("publickey") || !get("address").is_empty() {
            return Err("mixed authentication methods");
        }
        let auth = basic_header(headers).ok_or("invalid Basic authorization")?;
        masque["headers"] = json!({ "Authorization": auth });
    } else {
        private_key(&key).ok_or("missing or invalid WARP private key")?;
        public_key(get("publickey")).ok_or("missing or invalid WARP public key")?;
        let addresses = warp_addresses(get("address")).ok_or("missing or invalid WARP addresses")?;
        masque["warp"] = json!({ "privateKey": key, "publicKey": get("publickey"), "address": addresses });
    }
    let mut settings = json!({ "address": server, "port": port });
    if !get("dns").is_empty() {
        let mut dns = Vec::new();
        for ip in get("dns").split(',') {
            if dns.len() >= 16 || ip.parse::<IpAddr>().is_err() {
                return Err("invalid or excessive DNS addresses");
            }
            dns.push(ip);
        }
        settings["remoteDNS"] = json!(dns);
    }
    let fragment = decode(fragment)?;
    let name = match fragment.trim() {
        "" => format!("{}:{port}", links::host_for_uri(&server)),
        // Auto uses the node name verbatim alongside the sidecar's own outbound tags.
        name if name.eq_ignore_ascii_case("block") || name.eq_ignore_ascii_case(crate::gen_xray::ANTI_DPI_TAG) => format!("MASQUE ({name})"),
        name => links::simple_name("MASQUE", name.to_string()),
    };
    let raw = json!({
        "protocol": "masque", "settings": settings,
        "streamSettings": {
            "network": "masque", "security": "tls",
            "tlsSettings": { "serverName": sni, "alpn": [alpn] },
            "masqueSettings": masque
        }
    });
    // Charge only successful lines, including repeated links and the fixed JSON structure.
    *used = used.checked_add(2048 + rest.len() + server.len() + name.len() + sni.len())
        .filter(|&total| total <= MAX_TOTAL_BYTES).ok_or("too much data across MASQUE links")?;
    Ok(Node {
        name, server, port,
        protocol: Protocol::XrayOutbound { kind: "masque".into(), raw },
        transport: Transport::Tcp, tls: None, udp: true, mux: None,
    })
}

#[cfg(test)]
mod tests;

//! Import Mieru simple links. Each binding is a separate Mihomo proxy.
//! Keep all parse errors independent of the supplied text, including the query.

use std::net::{Ipv4Addr, Ipv6Addr};

use base64::{Engine as _, engine::general_purpose::STANDARD};
use percent_encoding::percent_decode_str;
use serde_json::json;

use crate::{Node, clash};

const MAX_BINDINGS: usize = 64;
const MAX_LINK_BYTES: usize = 16 * 1024;

/// Charge each binding for fixed fields plus the variable data copied into it.
/// The limit applies across all lines and is checked before expanding a link.
#[derive(Default)]
pub(crate) struct Budget {
    used: usize,
    expanded_ports: usize,
}

impl Budget {
    fn reserve(&mut self, count: usize, expanded_ports: usize, name: &str, pattern: &str) -> Result<(), &'static str> {
        // Mieru materializes each port, even when two bindings overlap. Check both
        // limits before charging either one so a skipped line consumes no budget.
        if self.expanded_ports + expanded_ports > usize::from(u16::MAX) {
            return Err("too many ports across Mieru bindings (maximum 65535)");
        }
        // The name is stored in both Node and its raw proxy. Input and count are bounded.
        let cost = count * (1024 + 2 * name.len() + pattern.len());
        if cost > 128 * 1024 || self.used + cost > 4 * 1024 * 1024 {
            return Err("too much data across Mieru bindings");
        }
        self.used += cost;
        self.expanded_ports += expanded_ports;
        Ok(())
    }
}

fn decode(s: &str) -> Result<String, &'static str> {
    for escape in s.split('%').skip(1) {
        if !escape.as_bytes().get(..2).is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)) {
            return Err("invalid percent escape");
        }
    }
    let text = percent_decode_str(s).decode_utf8().map_err(|_| "invalid UTF-8")?;
    if text.contains(char::is_control) {
        return Err("unexpected control character");
    }
    Ok(text.into_owned())
}

fn credential(s: &str) -> Result<String, &'static str> {
    let value = decode(s)?;
    if !(1..=64).contains(&value.len()) {
        return Err("username and password must each contain 1 to 64 bytes");
    }
    Ok(value)
}

fn server(host: &str) -> Option<String> {
    if let Some(ip) = host.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        ip.parse::<Ipv6Addr>().ok()?;
        return Some(ip.to_string());
    }
    if host.parse::<Ipv4Addr>().is_ok() {
        return Some(host.to_string());
    }
    let ascii = idna::domain_to_ascii(host).ok()?;
    let name = ascii.strip_suffix('.').unwrap_or(&ascii);
    if !crate::smart::is_dns_name(name)
        || name.contains('_')
        || name.split('.').any(|l| l.starts_with('-') || l.ends_with('-'))
        || name.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return None;
    }
    Some(ascii)
}

fn port(s: &str) -> Option<u16> {
    if s.len() > 5 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok().filter(|&p| p > 0)
}

fn port_range(s: &str) -> Option<std::ops::RangeInclusive<u16>> {
    let (begin, end) = s.split_once('-')?;
    let (begin, end) = (port(begin)?, port(end)?);
    (begin <= end).then_some(begin..=end)
}

pub(crate) fn range_start(s: &str) -> Option<u16> {
    Some(*port_range(s)?.start())
}

pub(crate) fn parse(rest: &str, budget: &mut Budget) -> Result<Vec<Node>, &'static str> {
    if rest.len() > MAX_LINK_BYTES {
        return Err("link is too long");
    }
    let (address, fragment) = rest.split_once('#').unwrap_or((rest, ""));
    let fragment = decode(fragment)?;
    if address.contains(char::is_whitespace) {
        return Err("unescaped whitespace");
    }
    let (authority, query) = address.split_once('?').ok_or("missing query")?;
    let (user, host) = authority.split_once('@').ok_or("missing credentials")?;
    if !user.chars().all(|c| !c.is_ascii() || c.is_ascii_alphanumeric() || "-._~!$&'()*+,=;:%".contains(c)) {
        return Err("invalid user information");
    }
    let (username, password) = user.split_once(':').ok_or("missing password")?;
    let username = credential(username)?;
    let password = credential(password)?;
    let server = server(host).ok_or("expected a hostname or IP address without a port")?;

    // Unlike the generic link query, these two lists are positional and allow repeats.
    let mut ports = Vec::new();
    let mut expanded_ports = 0;
    let mut protocols = Vec::new();
    let mut profile = None;
    let mut mtu = None;
    let mut multiplexing = None;
    let mut handshake = None;
    let mut pattern = None;
    for pair in query.split('&') {
        let (key, value) = pair.split_once('=').ok_or("malformed query")?;
        let key = decode(&key.replace('+', " "))?;
        let value = decode(&value.replace('+', " "))?;
        let slot = match key.as_str() {
            "port" => {
                if ports.len() >= MAX_BINDINGS {
                    return Err("too many port bindings");
                }
                expanded_ports += if port(&value).is_some() {
                    1
                } else {
                    port_range(&value).ok_or("invalid port or port range")?.len()
                };
                ports.push(value);
                continue;
            }
            "protocol" => {
                if protocols.len() >= MAX_BINDINGS {
                    return Err("too many protocols");
                }
                if !matches!(value.as_str(), "TCP" | "UDP") {
                    return Err("protocol must be TCP or UDP");
                }
                protocols.push(value);
                continue;
            }
            "profile" => &mut profile,
            "mtu" => &mut mtu,
            "multiplexing" => &mut multiplexing,
            "handshake-mode" => &mut handshake,
            "traffic-pattern" => &mut pattern,
            _ => return Err("unknown query parameter"),
        };
        if slot.replace(value).is_some() {
            return Err("duplicate query parameter");
        }
    }
    let profile = profile.as_deref().map(str::trim).filter(|p| !p.is_empty()).ok_or("missing profile")?;
    let fragment = fragment.trim();
    let name = if fragment.is_empty() { profile } else { fragment };
    if ports.is_empty() || ports.len() != protocols.len() {
        return Err("expected one protocol per port or range");
    }
    if !matches!(mtu.as_deref(), None | Some("0" | "1400")) {
        return Err("unsupported MTU. Omit mtu or use 0 or 1400");
    }
    let mut proxy = json!({
        "type": "mieru", "server": server, "username": username, "password": password, "udp": true
    });
    if let Some(level) = multiplexing {
        if !matches!(level.as_str(), "MULTIPLEXING_DEFAULT" | "MULTIPLEXING_OFF" | "MULTIPLEXING_LOW" | "MULTIPLEXING_MIDDLE" | "MULTIPLEXING_HIGH") {
            return Err("invalid multiplexing level");
        }
        proxy["multiplexing"] = level.into();
    }
    if let Some(mode) = handshake {
        if !matches!(mode.as_str(), "HANDSHAKE_DEFAULT" | "HANDSHAKE_STANDARD" | "HANDSHAKE_NO_WAIT") {
            return Err("invalid handshake mode");
        }
        proxy["handshake-mode"] = mode.into();
    }
    if let Some(value) = &pattern {
        let bytes = STANDARD.decode(value).map_err(|_| "invalid traffic pattern Base64")?;
        if bytes.is_empty() || traffic_pattern(&bytes).is_none() {
            return Err("invalid traffic pattern protobuf");
        }
        proxy["traffic-pattern"] = value.clone().into();
    }

    budget.reserve(ports.len(), expanded_ports, name, pattern.as_deref().unwrap_or_default())?;
    let multiple = ports.len() > 1;
    let mut nodes = Vec::with_capacity(ports.len());
    for (spec, protocol) in ports.into_iter().zip(protocols) {
        let mut entry = proxy.clone();
        let mut label = if multiple { format!("{name}:{spec}/{protocol}") } else { name.to_string() };
        // A prefix and suffix also protect country groups and their fastest selectors.
        if !crate::gen_mihomo::rule_server_name(&label) {
            label = format!("Mieru ({})", label.replace(',', " -"));
        }
        entry["name"] = label.into();
        entry["transport"] = protocol.into();
        if let Some(number) = port(&spec) {
            entry["port"] = number.into();
        } else {
            entry["port-range"] = spec.into();
        }
        nodes.push(clash::from_clash(&entry).map_err(|_| "invalid proxy")?);
    }
    Ok(nodes)
}

// The pinned v3.40.0 TrafficPattern (pkg/appctl/proto/base.proto) has two
// scalars and four flat submessages. Validate the wire data without rebuilding
// it, so Mihomo receives the original standard Base64 including padding.
fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 0x7f) << shift;
        if byte < 128 {
            return Some(value);
        }
    }
    None
}

fn block<'a>(bytes: &mut &'a [u8]) -> Option<&'a [u8]> {
    let len = usize::try_from(varint(bytes)?).ok()?;
    let (data, rest) = bytes.split_at_checked(len)?;
    *bytes = rest;
    Some(data)
}

fn traffic_pattern(mut bytes: &[u8]) -> Option<()> {
    // Tags encode (field number << 3) | wire type. Only nonce bounds depend on
    // other fields, and protobuf can merge them from separate nonce messages.
    let (mut min_len, mut max_len) = (None, None);
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        match tag {
            8 => {
                varint(&mut bytes)?; // int32 seed, including negative values
                continue;
            }
            16 if varint(&mut bytes)? <= 1 => continue, // unlockAll
            26 | 34 | 42 | 50 => {}
            _ => return None,
        }
        let mut nested = block(&mut bytes)?;
        while !nested.is_empty() {
            let field = varint(&mut nested)?;
            if (tag, field) == (34, 42) {
                let hex = block(&mut nested)?;
                if hex.len() > 24 || !hex.len().is_multiple_of(2) || !hex.iter().all(u8::is_ascii_hexdigit) {
                    return None;
                }
                continue;
            }
            let value = varint(&mut nested)?;
            match (tag, field) {
                (26, 8) | (34, 16) if value <= 1 => {} // booleans
                (26, 16) if value <= 100 => {}         // fragment delay
                (34, 8) if value <= 3 => {}            // nonce type
                (34, 24) if value <= 12 => min_len = Some(value),
                (34, 32) if value <= 12 => max_len = Some(value),
                (42, 8 | 16) if value <= 255 => {}     // padding lengths
                (50, 8) if value <= 4 => {}            // low entropy mode
                // Right rotations occupy the low nibble, left rotations the high nibble.
                (50, 16) if value <= 15 || (value <= 240 && value.is_multiple_of(16)) => {}
                _ => return None,
            }
        }
    }
    if matches!((min_len, max_len), (Some(min), Some(max)) if min > max) {
        return None;
    }
    Some(())
}

#[cfg(test)]
mod tests;

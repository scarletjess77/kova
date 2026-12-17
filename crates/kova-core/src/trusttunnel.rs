//! Import the static part of a TrustTunnel DEEP_LINK.md payload.
//! The optional subscription URL can contain credentials. Validate and discard it.

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::json;

use crate::{clash, links};

const MAX_LINK_BYTES: usize = 16 * 1024;
const MAX_ADDRESSES: usize = 64;
const SNAPSHOT: &str = "Imported static TrustTunnel settings only. The subscription will not refresh.";

// QUIC varints use the high two bits for the width. Keep tags at full width:
// a large unknown tag must never alias a known one on 32-bit platforms.
fn varint(bytes: &mut &[u8]) -> Result<u64, &'static str> {
    let (&first, rest) = bytes.split_first().ok_or("missing variable-length integer")?;
    let width = 1usize << (first >> 6);
    let (tail, rest) = rest.split_at_checked(width - 1).ok_or("truncated variable-length integer")?;
    *bytes = rest;
    Ok(tail.iter().fold(u64::from(first & 0x3f), |n, &b| (n << 8) | u64::from(b)))
}

fn block<'a>(bytes: &mut &'a [u8]) -> Result<&'a [u8], &'static str> {
    let len = usize::try_from(varint(bytes)?).map_err(|_| "field too large")?;
    let (value, rest) = bytes.split_at_checked(len).ok_or("truncated field")?;
    *bytes = rest;
    Ok(value)
}

fn text(bytes: &[u8]) -> Result<&str, &'static str> {
    let value = std::str::from_utf8(bytes).map_err(|_| "invalid UTF-8")?;
    if value.contains(char::is_control) {
        return Err("unexpected control character");
    }
    Ok(value)
}

fn flag(value: &[u8]) -> Result<bool, &'static str> {
    match value {
        [0] => Ok(false),
        [1] => Ok(true),
        _ => Err("invalid boolean"),
    }
}

fn address(value: &str) -> Option<(String, u16)> {
    let (host, port) = value.rsplit_once(':')?;
    if port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let port = port.parse::<u16>().ok().filter(|&p| p != 0)?;
    Some((links::simple_host(host)?, port))
}

fn subscription_url(value: &str) -> bool {
    let Some(rest) = value.strip_prefix("https://") else { return false };
    if rest.contains(char::is_whitespace) || rest.contains('\\')
        || rest.split('%').skip(1).any(|s| !s.as_bytes().get(..2).is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit)))
    {
        return false;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = match authority.split_once('@') {
        Some((user, host)) if !user.contains(['[', ']']) => host,
        Some(_) => return false,
        None => authority,
    };
    links::simple_host(host).is_some() || address(host).is_some()
}

#[derive(Default)]
struct Endpoint<'a> {
    hostname: String,
    addresses: Vec<(String, u16)>,
    custom_sni: Option<String>,
    username: &'a str,
    password: &'a str,
    name: &'a str,
    quic: bool,
    subscription: bool,
}

fn decode(mut bytes: &[u8]) -> Result<Endpoint<'_>, &'static str> {
    let mut endpoint = Endpoint::default();
    let mut version = 0;
    let mut skip_verification = false;
    let mut anti_dpi = false;
    let mut profile = 0;
    // Check wire encodings on every occurrence. Only addresses accumulate.
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        let mut value = block(&mut bytes)?;
        match tag {
            0 => {
                version = varint(&mut value)?;
                if !value.is_empty() {
                    return Err("invalid version");
                }
            }
            1 => endpoint.hostname = links::simple_host(text(value)?).ok_or("invalid hostname")?,
            2 => {
                if endpoint.addresses.len() >= MAX_ADDRESSES {
                    return Err("too many addresses");
                }
                endpoint.addresses.push(address(text(value)?).ok_or("invalid address or port")?);
            }
            3 => endpoint.custom_sni = Some(links::simple_host(text(value)?).ok_or("invalid custom SNI")?),
            4 => {
                flag(value)?; // IPv6 remains a local preference.
            }
            5 => endpoint.username = text(value)?,
            6 => endpoint.password = text(value)?,
            7 => skip_verification = flag(value)?,
            8 => return Err("embedded certificates are unsupported"),
            9 => endpoint.quic = match value {
                [1] => false,
                [2] => true,
                _ => return Err("invalid upstream protocol"),
            },
            10 => anti_dpi = flag(value)?,
            11 | 15 => return Err("TLS client random options are unsupported"),
            12 => endpoint.name = text(value)?.trim(),
            13 => {
                // Check the nested string list without applying remote DNS settings.
                while !value.is_empty() {
                    if text(block(&mut value)?)?.is_empty() {
                        return Err("empty DNS upstream");
                    }
                }
            }
            14 => {
                if !subscription_url(text(value)?) {
                    return Err("invalid HTTPS subscription address");
                }
                endpoint.subscription = true;
            }
            16 => profile = match value {
                [id @ 0..=6] => *id,
                _ => return Err("invalid TLS profile"),
            },
            _ => {}
        }
    }
    if version > 2 {
        return Err("unsupported version");
    }
    if skip_verification {
        return Err("disabling certificate verification is unsupported");
    }
    if anti_dpi || profile != 0 {
        return Err("unsupported anti-DPI or TLS profile");
    }
    if endpoint.hostname.is_empty() || endpoint.addresses.is_empty() || endpoint.username.is_empty() || endpoint.password.is_empty() {
        return Err(if endpoint.subscription {
            "subscription import requires complete static connection settings"
        } else {
            "missing static hostname, address or credentials"
        });
    }
    // Basic authentication splits the credentials at the first colon.
    if endpoint.username.contains(':') {
        return Err("invalid static credentials");
    }
    Ok(endpoint)
}

pub(crate) fn parse(rest: &str, used: &mut usize) -> Result<links::ParsedLine, &'static str> {
    let encoded = rest.strip_prefix('?').ok_or("expected tt://?")?;
    if encoded.len() > MAX_LINK_BYTES {
        return Err("link is too long");
    }
    let bytes = URL_SAFE_NO_PAD.decode(encoded).map_err(|_| "expected unpadded Base64URL")?;
    let ep = decode(&bytes)?;
    let name = if ep.name.is_empty() { &ep.hostname } else { ep.name };
    let name = links::simple_name("TrustTunnel", name.to_string());
    let sni = ep.custom_sni.as_ref().unwrap_or(&ep.hostname);

    // Names, servers and SNI live in both Node and raw. All strings are bounded
    // by the link or host limits, and at most 64 copies are charged per line.
    let count = ep.addresses.len();
    let common = 1024 + 2 * (name.len() + sni.len()) + ep.hostname.len() + ep.username.len() + ep.password.len();
    let cost: usize = ep.addresses.iter().map(|(host, _)| common + 4 * host.len()).sum();
    let total = used.checked_add(cost)
        .filter(|&n| cost <= 128 * 1024 && n <= 4 * 1024 * 1024)
        .ok_or("too much data across TrustTunnel addresses")?;

    let mut nodes = Vec::with_capacity(count);
    for (server, port) in ep.addresses {
        let label = if count > 1 { format!("{name} ({}:{port})", links::host_for_uri(&server)) } else { name.clone() };
        let mut proxy = json!({
            "name": label, "type": "trusttunnel", "server": server, "port": port,
            "username": ep.username, "password": ep.password, "sni": sni, "quic": ep.quic, "udp": true
        });
        if ep.custom_sni.is_some() {
            // Custom SNI changes the ClientHello only, never the certificate identity.
            proxy["name-cert-verify"] = ep.hostname.clone().into();
        }
        if !ep.quic {
            proxy["client-fingerprint"] = "chrome".into();
        }
        nodes.push(clash::from_clash(&proxy).map_err(|_| "invalid proxy")?);
    }
    *used = total;
    Ok((nodes, ep.subscription.then_some(SNAPSHOT)))
}

/// Share the static endpoint, preserving the original wire encoding of other fields.
pub(crate) fn for_share(encoded: &str) -> Option<String> {
    if encoded.len() > MAX_LINK_BYTES {
        return None;
    }
    let bytes = URL_SAFE_NO_PAD.decode(encoded).ok()?;
    decode(&bytes).ok()?;
    let mut remaining = bytes.as_slice();
    let mut kept = Vec::with_capacity(bytes.len());
    while !remaining.is_empty() {
        let field = remaining;
        let tag = varint(&mut remaining).ok()?;
        block(&mut remaining).ok()?;
        if tag != 14 {
            kept.extend_from_slice(&field[..field.len() - remaining.len()]);
        }
    }
    Some(URL_SAFE_NO_PAD.encode(kept))
}

#[cfg(test)]
mod tests;

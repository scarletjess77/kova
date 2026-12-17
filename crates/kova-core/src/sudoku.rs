//! Import Sudoku short links into a fixed set of Mihomo outbound options.

use std::net::Ipv6Addr;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde_json::json;

use crate::{Node, clash, links};

const MAX_LINK_BYTES: usize = 16 * 1024;
const MAX_ROTATION: usize = 16;
const MAX_TABLES: usize = 256;

// Deserialize the short form directly so duplicate fields (even escaped spellings),
// unknown options and explicit nulls fail instead of silently changing the settings.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ShortLink {
    h: String,
    p: u16,
    k: String,
    n: String,
    #[serde(rename = "m")]
    _mix_port: u16,
    a: String,
    e: String,
    x: bool,
    t: String,
    ts: Vec<String>,
    hd: bool,
    hm: String,
    ht: bool,
    hh: String,
    hx: String,
    hy: String,
}

fn valid_table(pattern: &str) -> bool {
    let mut pattern = pattern.trim().replace(' ', "");
    pattern.make_ascii_lowercase();
    pattern.len() == 8 && pattern.matches('x').count() == 2
        && pattern.matches('p').count() == 2 && pattern.matches('v').count() == 4
}

// An HTTP Host override may include a port. Brackets delimit an IPv6 literal.
fn mask_host(value: &str) -> Option<String> {
    if let Some(host) = links::simple_host(value) {
        return Some(links::host_for_uri(&host));
    }
    let (host, port) = value.rsplit_once(':')?;
    if port.len() > 5 || !port.bytes().all(|b| b.is_ascii_digit()) || port.parse::<u16>().ok()? == 0 {
        return None;
    }
    Some(format!("{}:{port}", links::host_for_uri(&links::simple_host(host)?)))
}

pub(crate) fn parse(rest: &str, tables: &mut usize) -> Result<Node, &'static str> {
    if rest.len() > MAX_LINK_BYTES {
        return Err("link is too long");
    }
    let bytes = URL_SAFE_NO_PAD.decode(rest).map_err(|_| "expected unpadded Base64URL")?;
    // Serde also accepts positional arrays for structs. Only named fields are valid here.
    if !bytes.trim_ascii_start().starts_with(b"{") {
        return Err("expected a JSON object");
    }
    // Decoder errors can contain private values. Only report static reasons.
    let link: ShortLink = serde_json::from_slice(&bytes).map_err(|_| "invalid or unsupported short link fields")?;
    let server = if link.h.parse::<Ipv6Addr>().is_ok() {
        link.h
    } else {
        links::simple_host(&link.h).ok_or("expected a hostname or IP address without a port")?
    };
    if link.p == 0 {
        return Err("invalid server port");
    }
    if link.k.trim().is_empty() || link.k.contains('\0') {
        return Err("invalid shared key");
    }
    if link.n.contains(char::is_control) {
        return Err("invalid name");
    }
    let name = match link.n.trim() {
        "" => format!("{}:{}", links::host_for_uri(&server), link.p),
        name => name.to_string(),
    };
    let table_type = match link.a.as_str() {
        "" | "entropy" | "prefer_entropy" => "prefer_entropy",
        "ascii" | "prefer_ascii" => "prefer_ascii",
        mode @ ("up_ascii_down_entropy" | "up_entropy_down_ascii") => mode,
        _ => return Err("invalid table type"),
    };
    // Mihomo's own cipher and padding defaults differ from the short-link decoder.
    let aead = match link.e.as_str() {
        "" => "none",
        method @ ("none" | "aes-128-gcm" | "chacha20-poly1305") => method,
        _ => return Err("invalid AEAD method"),
    };
    let mode = match link.hm.as_str() {
        "" => "legacy",
        mode @ ("legacy" | "stream" | "poll" | "auto" | "ws") => mode,
        _ => return Err("invalid HTTP mask mode"),
    };
    let multiplex = match link.hx.as_str() {
        "" => "off",
        mux @ ("off" | "auto" | "on") => mux,
        _ => return Err("invalid multiplex mode"),
    };
    // Mihomo constructs each rotation candidate, or one table without rotation.
    let count = link.ts.len().max(1);
    if count > MAX_ROTATION || *tables + count > MAX_TABLES {
        return Err("too many Sudoku tables");
    }
    if (!link.t.is_empty() && !valid_table(&link.t)) || link.ts.iter().any(|t| !valid_table(t)) {
        return Err("invalid custom table");
    }
    let mut proxy = json!({
        "name": links::simple_name("Sudoku", name), "type": "sudoku",
        "server": server, "port": link.p, "key": link.k, "udp": true,
        "table-type": table_type, "aead-method": aead, "enable-pure-downlink": !link.x,
        "padding-min": 5, "padding-max": 15, "http-mask": !link.hd,
        "http-mask-mode": mode, "http-mask-tls": link.ht, "multiplex": multiplex
    });
    if !link.t.is_empty() {
        proxy["custom-table"] = link.t.into();
    }
    if !link.ts.is_empty() {
        proxy["custom-tables"] = link.ts.into();
    }
    if !link.hh.is_empty() {
        proxy["http-mask-host"] = mask_host(&link.hh).ok_or("invalid HTTP mask host")?.into();
    }
    if !link.hy.is_empty() {
        let path = link.hy.trim_matches('/');
        if path.is_empty() || !path.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) {
            return Err("invalid HTTP mask path root");
        }
        proxy["path-root"] = path.into();
    }
    let node = clash::from_clash(&proxy).map_err(|_| "invalid proxy")?;
    *tables += count;
    Ok(node)
}

#[cfg(test)]
mod tests;

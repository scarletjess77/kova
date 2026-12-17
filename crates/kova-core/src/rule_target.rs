//! Specific server targets are stored as `server:<profile>/<fingerprint>/<name>`.
//! The profile and fingerprint identify the server. The saved name is a fallback
//! label for when the server is unavailable.

use std::collections::HashMap;

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::model::{Node, Protocol};
use crate::options::{PROXY, Rule};

pub const SERVER: &str = "server:";

/// The profile, fingerprint, and saved label of an explicit server selection.
pub fn server_parts(server: &str) -> Option<(&str, &str, &str)> {
    let (profile, rest) = server.strip_prefix(SERVER)?.split_once('/')?;
    let (fingerprint, name) = rest.split_once('/')?;
    (!profile.is_empty()
        && fingerprint.len() == 43
        && fingerprint.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        && !name.is_empty()).then_some((profile, fingerprint, name))
}

/// Stable server IDs and their current names in this config.
pub type ServerTargets = HashMap<String, String>;

pub(crate) fn node_server_targets<'a>(profile: &str, nodes: impl Iterator<Item = &'a Node>) -> ServerTargets {
    server_targets(profile, nodes.map(|node| {
        let data = serde_json::to_value(node).ok().map(|mut data| {
            // These raw protocols carry the original label as well as Node::name.
            if let Some(raw) = data.get_mut("raw").and_then(Value::as_object_mut) {
                match &node.protocol {
                    Protocol::Other { .. } => { raw.remove("name"); }
                    Protocol::XrayOutbound { .. } => { raw.remove("tag"); }
                    _ => {}
                }
            }
            // Keep the 0.7.1 identity in All profiles. These fields are now
            // derived from the native proxy, which is already hashed in full.
            if let Protocol::Other { kind, raw } = &node.protocol {
                match kind.as_str() {
                    "trusttunnel" => { data.as_object_mut().unwrap().remove("tls"); }
                    "mieru" if raw.get("port-range").is_some() => {
                        let port = match raw.get("port") {
                            Some(Value::String(s)) => s.parse::<u16>().ok(),
                            Some(Value::Number(n)) => n.as_u64().and_then(|p| u16::try_from(p).ok()),
                            _ => None,
                        };
                        data["port"] = port.unwrap_or_default().into();
                    }
                    _ => {}
                }
            }
            data
        });
        (node.name.as_str(), data)
    }))
}

pub(crate) fn server_targets<'a>(profile: &str, servers: impl IntoIterator<Item = (&'a str, Option<Value>)>) -> ServerTargets {
    if profile.is_empty() {
        return ServerTargets::new();
    }
    let mut counts = HashMap::new();
    let mut identities = HashMap::new();
    for (name, data) in servers {
        *counts.entry(name).or_insert(0) += 1;
        let Some(mut data) = data else { continue };
        let Some(fields) = data.as_object_mut() else { continue };
        fields.remove("name");
        data.sort_all_objects();
        if let Ok(bytes) = serde_json::to_vec(&data) {
            let fingerprint = URL_SAFE_NO_PAD.encode(Sha256::digest(bytes));
            identities.entry(fingerprint).and_modify(|previous| *previous = None).or_insert(Some(name));
        }
    }
    identities.into_iter().filter_map(|(fingerprint, name)| {
        let name = name?;
        (!name.is_empty() && counts[name] == 1).then(|| (format!("{SERVER}{profile}/{fingerprint}"), name.into()))
    }).collect()
}

pub(crate) fn resolve_server<'a>(server: &str, targets: &'a ServerTargets) -> Option<&'a String> {
    let (_, _, name) = server_parts(server)?;
    targets.get(&server[..server.len() - name.len() - 1])
}

/// Only a server actually emitted by the generator can provide a specific rule's
/// target. The saved token itself never goes into a core's rules.
pub(crate) fn for_mihomo(rule: &Rule, servers: &ServerTargets, exists: impl Fn(&str) -> bool) -> Rule {
    if let Some(server) = &rule.server {
        let target = resolve_server(server, servers).map_or_else(|| PROXY.into(), String::clone);
        Rule { target, server: None, ..rule.clone() }
    } else {
        rule.retargeted(exists)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn native_server_rules_keep_legacy_fingerprints_without_matching_by_name() {
        for (mut raw, old_port) in [
            (json!({"type":"mieru", "port-range":"8000-8010", "transport":"UDP"}), 0),
            (json!({"type":"mieru", "port":443, "transport":"TCP"}), 443),
            (json!({"type":"trusttunnel", "port":443, "sni":"vpn.example"}), 443),
        ] {
            raw["server"] = "edge.example".into();
            raw["username"] = "user".into();
            raw["password"] = "password".into();
            // The old identity included all native settings except the label.
            let legacy = json!({
                "server": "edge.example", "port": old_port, "udp": true,
                "type": "other", "kind": raw["type"], "raw": raw,
            });
            let old = server_targets("combined", [("Old", Some(legacy))]);
            let saved = format!("{}/Old", old.keys().next().unwrap());

            raw["name"] = "New".into();
            let node = crate::clash::from_clash(&raw).unwrap();
            let targets = node_server_targets("combined", [&node].into_iter());
            assert_eq!(resolve_server(&saved, &targets).map(String::as_str), Some("New"));

            raw["name"] = "Old".into();
            raw["password"] = "changed".into();
            let changed = crate::clash::from_clash(&raw).unwrap();
            let targets = node_server_targets("combined", [&changed].into_iter());
            assert!(resolve_server(&saved, &targets).is_none());
        }
    }
}

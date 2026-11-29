//! Setting and restoring the OS proxy.
//!
//! Before Kova changes the proxy it records the previous state in a marker file. A
//! clean disconnect restores it and deletes the marker; on the next launch after a
//! crash, [`recover`] finds the marker and restores it then.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::Error;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProxyState {
    pub enabled: bool,
    pub server: String,
    pub bypass: String,
    /// The desktop's own settings exactly as they were, where `enabled`/`server` can't
    /// hold them (see [`native`]): an automatic (PAC) setup on Linux, each network service
    /// of a Mac. Restoring puts these back instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub saved: Vec<Vec<String>>,
}

/// Saving and restoring the desktop's own proxy settings, as lists of strings: a
/// `["gnome", schema, key, value]` per GNOME setting (the value as gsettings prints it),
/// a `["kde", key, value]` per KDE one, and per Mac network service a
/// `["mac", service, kind, "Yes"/"No", host, port]` for each proxy kind plus a
/// `["mac", service, "bypass", domain…]`. Only reading command output and building
/// commands lives here, so it is tested on every platform.
// Each desktop uses its own part; Windows none.
#[allow(dead_code)]
pub(crate) mod native {
    /// GNOME's settings that Kova changes or that decide how they are used.
    pub const GNOME: &[(&str, &str)] = &[
        ("org.gnome.system.proxy", "ignore-hosts"),
        ("org.gnome.system.proxy", "autoconfig-url"),
        ("org.gnome.system.proxy.http", "host"),
        ("org.gnome.system.proxy.http", "port"),
        ("org.gnome.system.proxy.https", "host"),
        ("org.gnome.system.proxy.https", "port"),
        ("org.gnome.system.proxy.socks", "host"),
        ("org.gnome.system.proxy.socks", "port"),
        // Last, so it switches over once the rest is back.
        ("org.gnome.system.proxy", "mode"),
    ];

    /// KDE's: the kind of setup (0 none, 1 manual, 2 script, 3 automatic, 4 system) and
    /// the manual addresses Kova overwrites.
    pub const KDE: &[&str] = &["httpProxy", "httpsProxy", "socksProxy", "ProxyType"];

    /// A Mac's proxy kinds, with the networksetup words that read, set and switch each.
    pub const MAC: &[(&str, &str, &str, &str)] = &[
        ("web", "-getwebproxy", "-setwebproxy", "-setwebproxystate"),
        ("secure", "-getsecurewebproxy", "-setsecurewebproxy", "-setsecurewebproxystate"),
        ("socks", "-getsocksfirewallproxy", "-setsocksfirewallproxy", "-setsocksfirewallproxystate"),
    ];

    /// `networksetup -getwebproxy` and its siblings: (enabled, host, port).
    pub fn mac_proxy(output: &str) -> (bool, String, String) {
        let field = |k: &str| output.lines().find_map(|l| l.strip_prefix(k)).map(|v| v.trim().to_string()).unwrap_or_default();
        (field("Enabled:") == "Yes", field("Server:"), field("Port:"))
    }

    /// `networksetup -getproxybypassdomains`: one domain per line, or a sentence when
    /// there are none.
    pub fn mac_bypass(output: &str) -> Vec<String> {
        output.lines().map(str::trim).filter(|l| !l.is_empty() && !l.contains(' ')).map(String::from).collect()
    }

    pub fn bypass_domains(bypass: &str) -> impl Iterator<Item = &str> {
        bypass.split(';').filter(|b| !b.is_empty() && *b != "<local>")
    }

    pub fn gnome_bypass(bypass: &str) -> String {
        let domains: Vec<_> = bypass_domains(bypass).map(|b| format!("'{b}'")).collect();
        format!("[{}]", domains.join(", "))
    }

    pub fn mac_matches(entry: &[String], server: &str, bypass: Option<&str>) -> bool {
        match entry {
            [os, _, kind, domains @ ..] if os == "mac" && kind == "bypass" => {
                bypass.is_some_and(|bypass| domains.iter().map(String::as_str).eq(bypass_domains(bypass)))
            }
            [os, _, kind, on, addr, p] if os == "mac" && MAC.iter().any(|m| m.0 == kind) => {
                on == "Yes" && server.rsplit_once(':').is_some_and(|(host, port)| addr == host && p == port)
            }
            _ => false,
        }
    }

    pub fn linux_value(entry: &[String], server: &str, bypass: Option<&str>) -> Option<String> {
        let (host, port) = server.rsplit_once(':')?;
        match entry {
            [os, _, key, _] if os == "gnome" => match key.as_str() {
                "mode" => Some("'manual'".into()),
                "host" => Some(format!("'{host}'")),
                "port" => Some(port.into()),
                "ignore-hosts" => bypass.map(gnome_bypass),
                _ => None,
            },
            [os, key, _] if os == "kde" => match key.as_str() {
                "ProxyType" => Some("1".into()),
                "httpProxy" | "httpsProxy" | "socksProxy" => Some(format!("http://{host} {port}")),
                _ => None,
            },
            _ => None,
        }
    }

    pub fn linux_matches(entry: &[String], expected: &str) -> bool {
        entry.last().is_some_and(|value| value.strip_prefix("@as ").unwrap_or(value) == expected.strip_prefix("@as ").unwrap_or(expected))
    }

    pub fn linux_target(saved: &[Vec<String>], server: &str, bypass: &str) -> Vec<Vec<String>> {
        saved.iter().filter_map(|entry| {
            let value = linux_value(entry, server, Some(bypass))?;
            let mut entry = entry.clone();
            *entry.last_mut()? = value;
            Some(entry)
        }).collect()
    }

    /// Switch off, in settings about to be recorded as the previous ones, what already
    /// leads to `server`: Kova's own port is never a proxy to go back to.
    pub fn disown(saved: &mut [Vec<String>], server: &str) {
        let Some((host, port)) = server.rsplit_once(':') else { return };
        for entry in saved.iter_mut() {
            // A Mac switches each route of each network service on its own.
            if mac_matches(entry, server, None) {
                entry.truncate(3);
                entry.extend(["No".into(), String::new(), "0".into()]);
            }
        }
        // A Linux desktop has one switch for all its routes; the HTTP route names the proxy.
        let has = |wanted: &[&str]| saved.iter().any(|entry| entry.iter().map(String::as_str).eq(wanted.iter().copied()));
        let quoted = format!("'{host}'");
        let gnome = has(&["gnome", "org.gnome.system.proxy.http", "host", &quoted]) && has(&["gnome", "org.gnome.system.proxy.http", "port", port]);
        let kde = has(&["kde", "httpProxy", &format!("http://{host} {port}")]);
        for entry in saved.iter_mut() {
            match entry.as_mut_slice() {
                [os, schema, key, value] if gnome && os == "gnome" && schema == "org.gnome.system.proxy" && key == "mode" && value == "'manual'" => *value = "'none'".into(),
                [os, key, value] if kde && os == "kde" && key == "ProxyType" && value == "1" => *value = "0".into(),
                _ => {}
            }
        }
    }

    /// Compare the native settings Kova writes for each proxy and network service.
    pub fn matches(saved: &[Vec<String>], server: &str, bypass: &str) -> bool {
        saved.iter().all(|entry| {
            if entry.first().is_some_and(|os| os == "mac") {
                mac_matches(entry, server, Some(bypass))
            } else {
                linux_value(entry, server, Some(bypass)).is_none_or(|value| linux_matches(entry, &value))
            }
        })
    }

    pub fn mac_read_args(entry: &[String]) -> Option<[&str; 2]> {
        let [os, service, kind, ..] = entry else { return None };
        if os != "mac" {
            return None;
        }
        let command = if kind == "bypass" {
            "-getproxybypassdomains"
        } else {
            MAC.iter().find(|row| row.0 == kind)?.1
        };
        Some([command, service])
    }

    /// The entries a Mac apply will write, for just the services that were saved.
    pub fn mac_target(saved: &[Vec<String>], server: &str, bypass: &str) -> Vec<Vec<String>> {
        let Some((host, port)) = server.rsplit_once(':') else { return Vec::new() };
        saved
            .iter()
            .filter_map(|entry| {
                let [os, service, kind, ..] = entry.as_slice() else { return None };
                if os != "mac" {
                    return None;
                }
                let mut target = vec![os.clone(), service.clone(), kind.clone()];
                if kind == "bypass" {
                    target.extend(bypass_domains(bypass).map(String::from));
                } else {
                    target.extend(["Yes".into(), host.into(), port.into()]);
                }
                Some(target)
            })
            .collect()
    }

    /// The networksetup commands that put a Mac's saved settings back.
    pub fn mac_restore(saved: &[Vec<String>]) -> Vec<Vec<String>> {
        let mut out = Vec::new();
        for e in saved.iter().filter(|e| e.first().is_some_and(|t| t == "mac")) {
            let [_, svc, kind, rest @ ..] = e.as_slice() else { continue };
            if kind == "bypass" {
                let mut cmd = vec!["-setproxybypassdomains".to_string(), svc.clone()];
                if rest.is_empty() {
                    cmd.push("Empty".into());
                } else {
                    cmd.extend(rest.iter().cloned());
                }
                out.push(cmd);
                continue;
            }
            let (Some((_, _, set, state)), [on, host, port]) = (MAC.iter().find(|m| m.0 == kind), rest) else { continue };
            // Setting an address also switches the proxy on.
            if !host.is_empty() {
                out.push(vec![set.to_string(), svc.clone(), host.clone(), port.clone()]);
            }
            if on != "Yes" || host.is_empty() {
                out.push(vec![state.to_string(), svc.clone(), "off".into()]);
            }
        }
        out
    }

    /// The gsettings commands that put GNOME's saved settings back, in the order saved.
    pub fn gnome_restore(saved: &[Vec<String>]) -> Vec<Vec<String>> {
        saved
            .iter()
            .filter_map(|e| match e.as_slice() {
                [t, schema, key, value] if t == "gnome" => Some(vec!["set".into(), schema.clone(), key.clone(), value.clone()]),
                _ => None,
            })
            .collect()
    }

    /// KDE's saved settings as (key, value), in the order saved.
    pub fn kde_restore(saved: &[Vec<String>]) -> Vec<(String, String)> {
        saved
            .iter()
            .filter_map(|e| match e.as_slice() {
                [t, key, value] if t == "kde" => Some((key.clone(), value.clone())),
                _ => None,
            })
            .collect()
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Claim {
    #[serde(rename = "ours")]
    server: String,
    // Older markers only recorded the address.
    #[serde(default)]
    bypass: Option<String>,
}

impl Claim {
    fn matches(&self, now: &ProxyState) -> bool {
        if !now.enabled || now.server != self.server {
            return false;
        }
        let Some(bypass) = self.bypass.as_deref() else { return true };
        if now.saved.is_empty() {
            now.bypass == bypass
        } else {
            native::matches(&now.saved, &self.server, bypass)
        }
    }
}

#[derive(Clone, Copy)]
enum WindowsValue {
    Server,
    Bypass,
    Enabled,
}

// Set the endpoint and bypass before enabling. Recovery recognizes this same write order.
const WINDOWS_VALUES: [WindowsValue; 3] = [WindowsValue::Server, WindowsValue::Bypass, WindowsValue::Enabled];

impl WindowsValue {
    fn copy(self, to: &mut ProxyState, from: &ProxyState) {
        match self {
            Self::Server => to.server.clone_from(&from.server),
            Self::Bypass => to.bypass.clone_from(&from.bypass),
            Self::Enabled => to.enabled = from.enabled,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct WindowsWrite {
    from: ProxyState,
    to: ProxyState,
}

impl WindowsWrite {
    fn contains(&self, now: &ProxyState) -> bool {
        let mut step = self.from.clone();
        &step == now || WINDOWS_VALUES.into_iter().any(|value| {
            value.copy(&mut step, &self.to);
            &step == now
        })
    }
}

#[derive(Serialize, Deserialize)]
struct Marker {
    previous: ProxyState,
    #[serde(flatten)]
    claim: Claim,
    // Keep the old claim recoverable if Kova exits during a reconfiguration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replacing: Option<Claim>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    windows_write: Option<WindowsWrite>,
    // Record each Linux write before issuing it so recovery skips untouched keys.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    linux_attempted: Option<Vec<Vec<String>>>,
    // An address write turns a Mac route on before a separate command turns it off.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    mac_restoring: Vec<Vec<String>>,
}

/// `state` as a proxy to go back to: never one that leads to `server`, Kova's own port.
fn without_own_address(mut state: ProxyState, server: &str) -> ProxyState {
    if state.saved.is_empty() {
        if state.enabled && state.server == server {
            state.enabled = false;
            state.server.clear();
        }
    } else {
        native::disown(&mut state.saved, server);
    }
    state
}

impl Marker {
    /// The proxy is on and still at an address Kova claimed, whatever else was changed
    /// since. With Kova gone nothing answers there.
    fn points_here(&self, now: &ProxyState) -> bool {
        now.enabled && std::iter::once(&self.claim).chain(&self.replacing).any(|claim| claim.server == now.server)
    }

    /// The proxy leads to this listener: as Kova set it, or with something else changed.
    fn leads_to(&self, now: &ProxyState, host_port: &str) -> bool {
        self.matching_claim(now).is_some_and(|claim| claim.server == host_port) || (self.points_here(now) && now.server == host_port)
    }

    fn matching_claim(&self, now: &ProxyState) -> Option<&Claim> {
        if self.claim.matches(now) {
            Some(&self.claim)
        } else {
            self.replacing.as_ref().filter(|claim| claim.matches(now))
        }
    }

    fn restore_entries(&self, now: &ProxyState, mac: bool) -> (Vec<Vec<String>>, bool) {
        let mut entries = Vec::new();
        let mut missing = false;
        for entry in &self.previous.saved {
            let managed = if mac {
                native::mac_read_args(entry).is_some()
            } else {
                native::linux_value(entry, &self.claim.server, Some("")).is_some()
            };
            if !managed {
                continue;
            }
            let Some(current) = now.saved.iter().find(|current| same_setting(current, entry)) else {
                missing = true;
                continue;
            };
            let matches = |claim: &Claim| {
                if mac {
                    native::mac_matches(current, &claim.server, claim.bypass.as_deref())
                } else {
                    native::linux_value(entry, &claim.server, claim.bypass.as_deref()).is_some_and(|value| native::linux_matches(current, &value))
                }
            };
            let attempted = self.linux_attempted.as_ref().is_none_or(|entries| entries.iter().any(|attempted| same_setting(attempted, entry)));
            if current != entry && ((attempted && matches(&self.claim)) || self.replacing.as_ref().is_some_and(matches) || self.mac_restoring.contains(current)) {
                entries.push(entry.clone());
            }
        }
        if !mac {
            // Manual mode is shared by all the routes on a desktop. If a route's
            // current values are unknown or external, leave that desktop's mode alone.
            let mut keep_mode = Vec::new();
            for entry in &self.previous.saved {
                let [desktop, .., key, _] = entry.as_slice() else { continue };
                if !matches!(key.as_str(), "host" | "port" | "httpProxy" | "httpsProxy" | "socksProxy") {
                    continue;
                }
                let current = now.saved.iter().find(|current| same_setting(current, entry));
                if current != Some(entry) && !entries.contains(entry) {
                    keep_mode.push(desktop);
                }
            }
            entries.retain(|entry| match entry.as_slice() {
                [desktop, .., key, _] if matches!(key.as_str(), "mode" | "ProxyType") => !keep_mode.contains(&desktop),
                _ => true,
            });
        }
        (entries, missing)
    }

    fn read(path: &Path) -> Result<Option<Self>, Error> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes).ok()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn write(&self, path: &Path) -> Result<(), Error> {
        crate::store::write_atomic(path, &serde_json::to_vec(self).expect("json"))?;
        Ok(())
    }
}

pub fn enable(marker: &Path, host_port: &str, bypass: &str) -> Result<bool, Error> {
    let claim = Claim { server: host_port.into(), bypass: Some(bypass.into()) };
    enable_with(marker, claim, cfg!(windows), read_backend, imp::set, arm, forget)
}

fn enable_with(
    marker: &Path,
    claim: Claim,
    windows: bool,
    mut get: impl FnMut(&[Vec<String>]) -> Result<ProxyState, Error>,
    mut set: impl FnMut(&ProxyState) -> Result<(), Error>,
    arm: impl FnOnce(&Path),
    mut forget: impl FnMut(&Path) -> Result<(), Error>,
) -> Result<bool, Error> {
    let mut now = get(&[])?;
    let mut old = Marker::read(marker)?;
    // Resolve native settings from an earlier apply before taking a new baseline,
    // including Mac services that have since been disabled.
    if old.as_ref().is_some_and(|m| {
        m.windows_write.is_some() || (!m.previous.saved.is_empty() && (m.matching_claim(&now).is_none()
            || m.previous.saved.iter().any(|entry| !now.saved.iter().any(|current| same_setting(current, entry)))))
    }) {
        restore(marker, windows, &mut get, &mut set, &mut forget)?;
        now = get(&[])?;
        old = None;
    }
    let mac = has_mac_snapshot(&now);
    let owned = old.as_ref().and_then(|m| m.matching_claim(&now));
    if claim.matches(&now) {
        // The settings were already there. Only a matching marker proves we set them.
        return Ok(owned.is_some());
    }
    let bypass = claim.bypass.as_deref().unwrap_or_default();
    let target = ProxyState {
        enabled: true,
        server: claim.server.clone(),
        bypass: bypass.into(),
        saved: if mac { native::mac_target(&now.saved, &claim.server, bypass) } else { native::linux_target(&now.saved, &claim.server, bypass) },
    };
    let native_write = !target.saved.is_empty();
    let windows_write = windows.then(|| WindowsWrite { from: now.clone(), to: target.clone() });
    let replacing = owned.cloned();
    // Also when only something like the bypass list was changed since Kova set the
    // proxy: what was there before Kova stays the one to go back to.
    let still_here = old.as_ref().is_some_and(|m| m.points_here(&now));
    let previous = old.filter(|_| replacing.is_some() || still_here).map_or(now, |m| m.previous);
    let previous = without_own_address(previous, &claim.server);
    let mut m = Marker {
        previous,
        claim,
        replacing,
        windows_write,
        linux_attempted: (!windows && !mac && native_write).then(Vec::new),
        mac_restoring: Vec::new(),
    };
    m.write(marker)?;
    arm(marker);

    let applied = if m.linux_attempted.is_some() {
        // Persist the intent for each key before issuing its separate OS command.
        target.saved.iter().cloned().try_for_each(|entry| {
            m.linux_attempted.as_mut().expect("Linux write journal").push(entry.clone());
            m.write(marker)?;
            set(&ProxyState { saved: vec![entry], ..Default::default() })
        })
    } else {
        set(&target)
    };
    if let Err(e) = applied {
        // Keep the journal if rollback fails; the next cleanup can resume it.
        if windows || native_write {
            restore(marker, windows, &mut get, &mut set, &mut forget)?;
        }
        return Err(e);
    }

    let now = get(&[])?;
    if m.claim.matches(&now) {
        let replaced = m.replacing.take().is_some();
        let finished_write = m.windows_write.take().is_some();
        if replaced || finished_write {
            m.write(marker)?;
        }
        return Ok(true);
    }
    if windows || native_write {
        restore(marker, windows, &mut get, &mut set, &mut forget)?;
        return Ok(false);
    }
    let owned = m.matching_claim(&now);
    if owned.is_none() {
        forget(marker)?;
    }
    Ok(owned.is_some_and(|claim| claim.server == target.server))
}

fn arm(_marker: &Path) {
    #[cfg(windows)]
    imp::arm_restore(_marker);
}

fn remove_marker(marker: &Path) -> Result<(), Error> {
    match std::fs::remove_file(marker) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

fn forget(marker: &Path) -> Result<(), Error> {
    remove_marker(marker)?;
    #[cfg(windows)]
    imp::disarm_restore();
    Ok(())
}

fn same_setting(a: &[String], b: &[String]) -> bool {
    match (a, b) {
        ([os, key, _], [other_os, other_key, _]) if os == "kde" => os == other_os && key == other_key,
        ([os, group, key, ..], [other_os, other_group, other_key, ..]) => os == other_os && group == other_group && key == other_key,
        _ => false,
    }
}

fn read_backend(_saved: &[Vec<String>]) -> Result<ProxyState, Error> {
    #[cfg(unix)]
    if !_saved.is_empty() {
        return imp::get_saved(_saved);
    }
    imp::get()
}

fn has_mac_snapshot(state: &ProxyState) -> bool {
    state.saved.iter().any(|entry| entry.first().is_some_and(|os| os == "mac"))
}

fn restore(
    marker: &Path,
    windows: bool,
    mut get: impl FnMut(&[Vec<String>]) -> Result<ProxyState, Error>,
    mut set: impl FnMut(&ProxyState) -> Result<(), Error>,
    mut forget: impl FnMut(&Path) -> Result<(), Error>,
) -> Result<bool, Error> {
    let Some(mut m) = Marker::read(marker)? else { return Ok(false) };
    // A marker from an earlier version may name Kova's own port as the previous proxy.
    for claim in std::iter::once(&m.claim).chain(&m.replacing) {
        m.previous = without_own_address(std::mem::take(&mut m.previous), &claim.server);
    }
    let now = get(&m.previous.saved)?;
    let restored = if windows {
        let mut owned = m.windows_write.as_ref().map_or_else(|| m.matching_claim(&now).is_some(), |write| write.contains(&now));
        if !owned && m.points_here(&now) {
            // Something else was changed, such as the bypass list, but the proxy still
            // leads to Kova's port, which would leave the computer offline. Put the
            // previous proxy back; a proxy that was in use keeps its own list, and with
            // none the changed list stays.
            if !m.previous.enabled {
                m.previous.bypass.clone_from(&now.bypass);
            }
            owned = true;
        }
        if owned && now != m.previous {
            m.windows_write = Some(WindowsWrite { from: now, to: m.previous.clone() });
            m.write(marker)?;
            set(&m.previous)?;
            if get(&[])? != m.previous {
                return Err(Error::Other("could not verify restoration of the Windows proxy".into()));
            }
            true
        } else {
            false
        }
    } else if has_mac_snapshot(&m.previous) || has_mac_snapshot(&now) {
        let (target, missing) = m.restore_entries(&now, true);
        let restored = !target.is_empty();
        for entry in target {
            // A crash after writing the address but before disabling this route must
            // still let us finish that route on the next cleanup.
            if matches!(entry.as_slice(), [_, _, _, on, host, _] if on == "No" && !host.is_empty()) {
                let mut intermediate = entry.clone();
                intermediate[3] = "Yes".into();
                if !m.mac_restoring.contains(&intermediate) {
                    m.mac_restoring.push(intermediate);
                    m.write(marker)?;
                }
            }
            let pending = m.mac_restoring.len();
            m.mac_restoring.retain(|entry_in_progress| entry_in_progress.get(..3) != entry.get(..3));
            set(&ProxyState { saved: vec![entry], ..Default::default() })?;
            if m.mac_restoring.len() != pending {
                m.write(marker)?;
            }
        }
        if missing {
            m.previous.saved.retain(|entry| !now.saved.iter().any(|current| same_setting(current, entry)));
            m.write(marker)?;
            return Err(Error::Other("could not read all saved macOS proxy settings".into()));
        }
        restored
    } else if !m.previous.saved.is_empty() || !now.saved.is_empty() {
        let (saved, missing) = m.restore_entries(&now, false);
        let restored = !saved.is_empty();
        if restored {
            set(&ProxyState { saved, ..Default::default() })?;
        }
        if missing {
            return Err(Error::Other("could not read all saved Linux proxy settings".into()));
        }
        restored
    } else {
        let owned = m.matching_claim(&now).is_some();
        if owned {
            set(&m.previous)?;
        }
        owned
    };
    forget(marker)?;
    Ok(restored)
}

/// Give back the proxy recorded by this Kova instance.
pub fn disable(marker: &Path) -> Result<(), Error> {
    recover(marker).map(|_| ())
}

/// Whether the Kova that set the proxy is still serving it: something answers on its
/// port. A restore at sign-in then leaves it alone.
pub fn still_served(marker: &Path) -> bool {
    let Ok(Some(m)) = Marker::read(marker) else { return false };
    let Ok(now) = imp::get() else { return false };
    m.points_here(&now) && answers(&now.server)
}

/// Whether something accepts connections at `server`.
fn answers(server: &str) -> bool {
    let Ok(addr) = server.parse::<std::net::SocketAddr>() else { return false };
    std::net::TcpStream::connect_timeout(&addr, std::time::Duration::from_millis(400)).is_ok()
}

/// Whether a claim for this listener still matches the system proxy.
pub fn is_ours(marker: &Path, host_port: &str) -> Result<bool, Error> {
    let Some(m) = Marker::read(marker)? else { return Ok(false) };
    Ok(m.matching_claim(&imp::get()?).is_some_and(|claim| claim.server == host_port))
}

/// Whether the system proxy leads to this listener, as Kova set it or with something else
/// changed since, such as the bypass list. With nothing listening there, apps that use the
/// proxy are offline: what the kill switch wants.
pub fn leads_here(marker: &Path, host_port: &str) -> Result<bool, Error> {
    let Some(m) = Marker::read(marker)? else { return Ok(false) };
    Ok(m.leads_to(&imp::get()?, host_port))
}

/// Undo what the marker records.
pub fn recover(marker: &Path) -> Result<bool, Error> {
    restore(marker, cfg!(windows), read_backend, imp::set, forget)
}

/// Call at startup, before Kova starts a core: undo a proxy left behind by a crash.
pub fn recover_at_startup(marker: &Path) -> Result<bool, Error> {
    restore_at_startup(marker, cfg!(windows), read_backend, imp::set, forget, answers)
}

fn restore_at_startup(
    marker: &Path,
    windows: bool,
    mut get: impl FnMut(&[Vec<String>]) -> Result<ProxyState, Error>,
    set: impl FnMut(&ProxyState) -> Result<(), Error>,
    mut forget: impl FnMut(&Path) -> Result<(), Error>,
    answers: impl FnOnce(&str) -> bool,
) -> Result<bool, Error> {
    if windows && let Some(m) = Marker::read(marker)? {
        let now = get(&[])?;
        let as_left = m.windows_write.as_ref().map_or_else(|| m.matching_claim(&now).is_some(), |write| write.contains(&now));
        // At Kova's address but not as Kova left it, and something answers there although
        // Kova has started nothing: another app's proxy (7890 is a common port).
        if !as_left && m.points_here(&now) && answers(&now.server) {
            forget(marker)?;
            return Ok(false);
        }
    }
    restore(marker, windows, get, set, forget)
}

pub fn current() -> Result<ProxyState, Error> {
    imp::get()
}

#[cfg(windows)]
mod imp {
    use super::{ProxyState, WINDOWS_VALUES, WindowsValue};
    use crate::Error;
    use winreg::RegKey;
    use winreg::enums::{HKEY_CURRENT_USER, KEY_READ, KEY_WRITE};
    use winreg::types::FromRegValue;

    const KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Internet Settings";
    const RUN_ONCE: &str = r"Software\Microsoft\Windows\CurrentVersion\RunOnce";
    const RESTORE: &str = "KovaRestoreProxy";

    /// Kova may not get to give the proxy back: Windows shutting down or the user
    /// signing out, a crash, ending it in Task Manager. Until Kova runs again the
    /// computer would have no internet, so while it holds the proxy Windows is asked to
    /// run `kova.exe --restore-proxy` once at the next sign-in; giving the proxy back
    /// takes the request away.
    pub fn arm_restore(marker: &std::path::Path) {
        let (Ok(exe), Some(root)) = (std::env::current_exe(), marker.parent().and_then(std::path::Path::parent)) else { return };
        if let Ok((k, _)) = RegKey::predef(HKEY_CURRENT_USER).create_subkey(RUN_ONCE) {
            let _ = k.set_value(RESTORE, &format!("\"{}\" --restore-proxy \"{}\"", exe.display(), root.display()));
        }
    }

    pub fn disarm_restore() {
        if let Ok(k) = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(RUN_ONCE, KEY_READ | KEY_WRITE) {
            let _ = k.delete_value(RESTORE);
        }
    }

    fn value<T: FromRegValue + Default>(key: &RegKey, name: &str) -> std::io::Result<T> {
        match key.get_value(name) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(T::default()),
            result => result,
        }
    }

    pub fn get() -> Result<ProxyState, Error> {
        let k = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(KEY, KEY_READ)?;
        Ok(ProxyState {
            enabled: value::<u32>(&k, "ProxyEnable")? == 1,
            server: value(&k, "ProxyServer")?,
            bypass: value(&k, "ProxyOverride")?,
            saved: Vec::new(),
        })
    }

    pub fn set(s: &ProxyState) -> Result<(), Error> {
        let k = RegKey::predef(HKEY_CURRENT_USER).open_subkey_with_flags(KEY, KEY_READ | KEY_WRITE)?;
        for value in WINDOWS_VALUES {
            match value {
                WindowsValue::Server => k.set_value("ProxyServer", &s.server)?,
                WindowsValue::Bypass => k.set_value("ProxyOverride", &s.bypass)?,
                WindowsValue::Enabled => k.set_value("ProxyEnable", &(s.enabled as u32))?,
            }
        }
        // Tell running WinINet clients (Edge, Chrome, most apps) to re-read the settings.
        unsafe {
            use windows_sys::Win32::Networking::WinInet::{INTERNET_OPTION_REFRESH, INTERNET_OPTION_SETTINGS_CHANGED, InternetSetOptionW};
            InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_SETTINGS_CHANGED, std::ptr::null(), 0);
            InternetSetOptionW(std::ptr::null(), INTERNET_OPTION_REFRESH, std::ptr::null(), 0);
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::{ProxyState, native};
    use crate::Error;
    use std::process::Command;

    fn read(args: &[&str]) -> Result<String, Error> {
        let out = Command::new("networksetup").args(args).output()?;
        if !out.status.success() {
            return Err(Error::Other(format!("networksetup {} failed: {}", args[0], String::from_utf8_lossy(&out.stderr).trim())));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }

    fn services() -> Result<Vec<String>, Error> {
        let out = read(&["-listallnetworkservices"])?;
        Ok(out.lines().skip(1).filter(|l| !l.starts_with('*')).map(String::from).collect())
    }

    fn read_entry(entry: &[String]) -> Result<Vec<String>, Error> {
        let Some(args) = native::mac_read_args(entry) else { return Err(Error::Other("invalid macOS proxy setting".into())) };
        let output = read(&args)?;
        let mut entry = entry[..3].to_vec();
        if entry[2] == "bypass" {
            entry.extend(native::mac_bypass(&output));
        } else {
            let (on, host, port) = native::mac_proxy(&output);
            if port.is_empty() || !output.lines().any(|line| line.starts_with("Enabled:")) {
                return Err(Error::Other(format!("could not read the {} proxy for {}", entry[2], entry[1])));
            }
            entry.extend([if on { "Yes" } else { "No" }.into(), host, port]);
        }
        Ok(entry)
    }

    /// Snapshot enabled network services when applying the proxy.
    pub fn get() -> Result<ProxyState, Error> {
        let mut state = ProxyState::default();
        for svc in services()? {
            for kind in native::MAC.iter().map(|row| row.0).chain(["bypass"]) {
                let entry = read_entry(&["mac".into(), svc.clone(), kind.into()])?;
                if state.saved.is_empty() {
                    state.enabled = entry[3] == "Yes";
                    state.server = format!("{}:{}", entry[4], entry[5]);
                }
                state.saved.push(entry);
            }
        }
        Ok(state)
    }

    /// Query the saved names directly so disabling a network service does not hide its
    /// proxy settings. Missing entries remain unresolved in the recovery marker.
    pub fn get_saved(saved: &[Vec<String>]) -> Result<ProxyState, Error> {
        let saved = saved.iter().filter_map(|entry| read_entry(entry).ok()).collect();
        Ok(ProxyState { saved, ..Default::default() })
    }

    pub fn set(s: &ProxyState) -> Result<(), Error> {
        for cmd in native::mac_restore(&s.saved) {
            let args: Vec<&str> = cmd.iter().map(String::as_str).collect();
            read(&args)?;
        }
        Ok(())
    }

}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    //! GNOME (gsettings) and KDE (kwriteconfig) desktops.
    use super::{ProxyState, native};
    use crate::Error;
    use std::process::Command;

    /// A setting as gsettings prints it (`'auto'`, `['localhost']`, `8080`), which is
    /// also what `gsettings set` takes back.
    fn gs_raw(args: &[&str]) -> Option<String> {
        Command::new("gsettings").args(args).output().ok().filter(|o| o.status.success()).map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    }

    fn kde_read(key: &str) -> Option<String> {
        ["kreadconfig6", "kreadconfig5"].iter().find_map(|tool| {
            Command::new(tool)
                .args(["--file", "kioslaverc", "--group", "Proxy Settings", "--key", key])
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        })
    }

    fn read_entry(entry: &[String]) -> Option<Vec<String>> {
        let value = match entry {
            [os, schema, key, _] if os == "gnome" => gs_raw(&["get", schema, key])?,
            [os, key, _] if os == "kde" => kde_read(key)?,
            _ => return None,
        };
        let mut entry = entry.to_vec();
        *entry.last_mut()? = value;
        Some(entry)
    }

    pub fn get_saved(saved: &[Vec<String>]) -> Result<ProxyState, Error> {
        let saved = saved.iter().filter_map(|entry| read_entry(entry)).collect();
        Ok(ProxyState { saved, ..Default::default() })
    }

    pub fn get() -> Result<ProxyState, Error> {
        let gnome: Vec<_> = native::GNOME.iter().map(|(schema, key)| vec!["gnome".into(), (*schema).into(), (*key).into(), String::new()]).collect();
        let kde: Vec<_> = native::KDE.iter().map(|key| vec!["kde".into(), (*key).into(), String::new()]).collect();
        let mut saved = Vec::new();
        for desktop in [gnome, kde] {
            let settings: Vec<_> = desktop.iter().filter_map(|entry| read_entry(entry)).collect();
            if !settings.is_empty() && settings.len() != desktop.len() {
                return Err(Error::Other(format!("could not read all {} proxy settings", desktop[0][0])));
            }
            saved.extend(settings);
        }

        let gnome = |schema: &str, key: &str| saved.iter().find_map(|entry| match entry.as_slice() {
            [os, group, name, value] if os == "gnome" && group == schema && name == key => Some(value.trim_matches('\'')),
            _ => None,
        });
        let kde = |key: &str| saved.iter().find_map(|entry| match entry.as_slice() {
            [os, name, value] if os == "kde" && name == key => Some(value.as_str()),
            _ => None,
        });
        let (enabled, server) = if let Some(mode) = gnome("org.gnome.system.proxy", "mode") {
            let host = gnome("org.gnome.system.proxy.http", "host").unwrap_or_default();
            let port = gnome("org.gnome.system.proxy.http", "port").unwrap_or_default();
            (mode == "manual", format!("{host}:{port}"))
        } else if let Some(kind) = kde("ProxyType") {
            let http = kde("httpProxy").unwrap_or_default().trim_start_matches("http://");
            let (host, port) = http.split_once(' ').unwrap_or((http, ""));
            (kind == "1", format!("{host}:{}", port.trim()))
        } else {
            (false, String::new())
        };
        Ok(ProxyState { enabled, server, saved, ..Default::default() })
    }

    fn kde_write(key: &str, value: &str) -> bool {
        ["kwriteconfig6", "kwriteconfig5"]
            .iter()
            .any(|tool| Command::new(tool).args(["--file", "kioslaverc", "--group", "Proxy Settings", "--key", key, value]).status().is_ok_and(|st| st.success()))
    }

    pub fn set(s: &ProxyState) -> Result<(), Error> {
        let mut failed = None;
        for cmd in native::gnome_restore(&s.saved) {
            let args: Vec<&str> = cmd.iter().map(String::as_str).collect();
            if gs_raw(&args).is_none() {
                failed = Some(format!("could not write the GNOME proxy setting {} {}", args[1], args[2]));
            }
        }
        for (key, value) in native::kde_restore(&s.saved) {
            if !kde_write(&key, &value) {
                failed = Some(format!("could not write the KDE proxy setting {key}"));
            }
        }
        failed.map_or(Ok(()), |message| Err(Error::Other(message)))
    }

}

#[cfg(test)]
mod tests {
    use super::native::*;
    use super::*;
    use std::cell::RefCell;
    use std::collections::VecDeque;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn a_macs_services_are_put_back_one_by_one() {
        let on = "Enabled: Yes\nServer: corp.example\nPort: 3128\nAuthenticated Proxy Enabled: 0\n";
        assert_eq!(mac_proxy(on), (true, "corp.example".into(), "3128".into()));
        let never = "Enabled: No\nServer: \nPort: 0\nAuthenticated Proxy Enabled: 0\n";
        assert_eq!(mac_proxy(never), (false, String::new(), "0".into()));
        assert_eq!(mac_bypass("*.local\n169.254/16\n"), v(&["*.local", "169.254/16"]));
        assert!(mac_bypass("There aren't any bypass domains set on Wi-Fi.\n").is_empty());

        let saved = vec![
            v(&["mac", "Wi-Fi", "web", "No", "", "0"]),
            v(&["mac", "Wi-Fi", "secure", "No", "old.example", "8080"]),
            v(&["mac", "Wi-Fi", "bypass"]),
            v(&["mac", "USB LAN", "web", "Yes", "corp.example", "3128"]),
            v(&["mac", "USB LAN", "bypass", "*.local"]),
        ];
        assert_eq!(
            mac_restore(&saved),
            vec![
                v(&["-setwebproxystate", "Wi-Fi", "off"]),
                // The old address comes back, still switched off.
                v(&["-setsecurewebproxy", "Wi-Fi", "old.example", "8080"]),
                v(&["-setsecurewebproxystate", "Wi-Fi", "off"]),
                v(&["-setproxybypassdomains", "Wi-Fi", "Empty"]),
                // A service that had its own proxy on keeps it.
                v(&["-setwebproxy", "USB LAN", "corp.example", "3128"]),
                v(&["-setproxybypassdomains", "USB LAN", "*.local"]),
            ]
        );
    }

    #[test]
    fn an_automatic_linux_setup_comes_back_as_it_was() {
        let saved = vec![
            v(&["gnome", "org.gnome.system.proxy", "ignore-hosts", "['localhost', '127.0.0.0/8']"]),
            v(&["gnome", "org.gnome.system.proxy", "autoconfig-url", "'http://wpad.example/proxy.pac'"]),
            v(&["gnome", "org.gnome.system.proxy", "mode", "'auto'"]),
            v(&["kde", "httpProxy", ""]),
            v(&["kde", "ProxyType", "2"]),
            v(&["mac", "Wi-Fi", "bypass"]),
        ];
        assert_eq!(
            gnome_restore(&saved),
            vec![
                v(&["set", "org.gnome.system.proxy", "ignore-hosts", "['localhost', '127.0.0.0/8']"]),
                v(&["set", "org.gnome.system.proxy", "autoconfig-url", "'http://wpad.example/proxy.pac'"]),
                v(&["set", "org.gnome.system.proxy", "mode", "'auto'"]),
            ]
        );
        assert_eq!(kde_restore(&saved), vec![("httpProxy".to_string(), String::new()), ("ProxyType".to_string(), "2".to_string())]);
        assert_eq!(GNOME.last(), Some(&("org.gnome.system.proxy", "mode")), "the mode switches over last");
        assert_eq!(KDE.last(), Some(&"ProxyType"));
    }

    const ADDRESS: &str = "127.0.0.1:7890";

    fn proxy(bypass: &str) -> ProxyState {
        ProxyState { enabled: true, server: ADDRESS.into(), bypass: bypass.into(), saved: Vec::new() }
    }

    fn marker_for(previous: ProxyState, bypass: &str) -> Marker {
        Marker {
            previous,
            claim: Claim { server: ADDRESS.into(), bypass: Some(bypass.into()) },
            replacing: None,
            windows_write: None,
            linux_attempted: None,
            mac_restoring: Vec::new(),
        }
    }

    #[test]
    fn no_valid_claim_means_no_proxy_access() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        for file in [None, Some(b"invalid marker")] {
            if let Some(bytes) = file {
                std::fs::write(&marker, bytes).unwrap();
            }
            assert!(!restore(&marker, false, |_| panic!("read proxy"), |_| panic!("set proxy"), |_| panic!("remove marker")).unwrap());
        }
    }

    #[test]
    fn a_previous_proxy_at_kovas_own_address_is_not_written_back() {
        // A marker 0.4.1 could write: also for the claim it was replacing.
        for replacing in [None, Some(Claim { server: ADDRESS.into(), bypass: Some("older".into()) })] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("proxy.json");
            let mut m = marker_for(proxy("previous bypass"), "kova bypass");
            m.replacing = replacing;
            m.write(&marker).unwrap();
            let os = RefCell::new(FakeWindows::new(proxy("kova bypass")));
            assert!(recover_windows(&marker, &os).unwrap());
            assert_eq!(os.borrow().state, ProxyState { bypass: "previous bypass".into(), ..Default::default() });
            assert!(!marker.exists());
        }
    }

    #[test]
    fn at_startup_another_apps_proxy_at_the_same_address_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        marker_for(ProxyState::default(), "kova bypass").write(&marker).unwrap();
        let startup = |answers: bool, os: &RefCell<FakeWindows>| {
            restore_at_startup(&marker, true, |_| os.borrow_mut().get(), |state| os.borrow_mut().set(state), remove_marker, |server| {
                assert_eq!(server, ADDRESS);
                answers
            })
        };
        let os = RefCell::new(FakeWindows::new(proxy("external bypass")));
        assert!(!startup(true, &os).unwrap());
        assert_eq!(os.borrow().writes, 0);
        assert!(!marker.exists());

        // Nothing answers there: the proxy is a dead one and goes.
        marker_for(ProxyState::default(), "kova bypass").write(&marker).unwrap();
        assert!(startup(false, &os).unwrap());
        assert!(!os.borrow().state.enabled);

        // Exactly as Kova left it: given back, whatever answers.
        marker_for(ProxyState::default(), "kova bypass").write(&marker).unwrap();
        let os = RefCell::new(FakeWindows::new(proxy("kova bypass")));
        assert!(startup(true, &os).unwrap());
        assert!(!os.borrow().state.enabled);
    }

    #[test]
    fn an_edited_bypass_list_keeps_the_kill_switchs_hold() {
        let m = marker_for(ProxyState::default(), "kova bypass");
        let edited = proxy("edited bypass");
        assert!(m.matching_claim(&edited).is_none());
        assert!(m.leads_to(&edited, ADDRESS), "apps are still offline behind Kova's port");
        assert!(!m.leads_to(&ProxyState { enabled: false, ..edited.clone() }, ADDRESS));
        assert!(!m.leads_to(&ProxyState { server: "corp.example:3128".into(), ..edited.clone() }, ADDRESS));
        assert!(!m.leads_to(&edited, "127.0.0.1:1"));
    }

    #[test]
    fn another_apps_proxy_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        let elsewhere = ProxyState { server: "127.0.0.1:8080".into(), ..proxy("kova bypass") };
        let switched_off = ProxyState { enabled: false, ..proxy("external bypass") };
        for other in [elsewhere, switched_off] {
            marker_for(ProxyState::default(), "kova bypass").write(&marker).unwrap();
            assert!(!restore(&marker, true, |_| Ok(other.clone()), |_| panic!("set proxy"), remove_marker).unwrap());
            assert!(!marker.exists());
        }
    }

    #[test]
    fn an_edited_bypass_list_does_not_leave_the_proxy_on_kovas_port() {
        let corporate = ProxyState { enabled: true, server: "corp.example:3128".into(), bypass: "old bypass".into(), ..Default::default() };
        let own = proxy("old bypass");
        let off = |server: &str| ProxyState { enabled: false, server: server.into(), bypass: "edited bypass".into(), ..Default::default() };
        for (previous, wanted) in [(prior_windows_proxy(), off("corp.example:3128")), (corporate.clone(), corporate), (own, off(""))] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("proxy.json");
            marker_for(previous, "kova bypass").write(&marker).unwrap();
            let os = RefCell::new(FakeWindows::new(proxy("edited bypass")));
            assert!(recover_windows(&marker, &os).unwrap());
            assert_eq!(os.borrow().state, wanted);
            assert!(!marker.exists());
        }
    }

    #[test]
    fn an_interrupted_restore_of_an_edited_proxy_keeps_the_edited_list() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        marker_for(prior_windows_proxy(), "kova bypass").write(&marker).unwrap();
        let os = RefCell::new(FakeWindows::new(proxy("edited bypass")));
        os.borrow_mut().fail_writes.push_back(1);
        assert!(recover_windows(&marker, &os).is_err());
        assert!(recover_windows(&marker, &os).unwrap());
        assert_eq!(os.borrow().state, ProxyState { bypass: "edited bypass".into(), ..prior_windows_proxy() });
    }

    #[test]
    fn applying_over_an_edited_proxy_keeps_the_baseline_from_before_kova() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        marker_for(prior_windows_proxy(), "kova bypass").write(&marker).unwrap();
        let os = RefCell::new(FakeWindows::new(proxy("edited bypass")));
        assert!(enable_windows(&marker, &os).unwrap());
        assert_eq!(Marker::read(&marker).unwrap().unwrap().previous, prior_windows_proxy());
        assert!(recover_windows(&marker, &os).unwrap());
        assert_eq!(os.borrow().state, prior_windows_proxy());
    }

    #[test]
    fn kovas_own_address_is_never_recorded_as_the_previous_proxy() {
        // Left behind with no marker, then taken again with another bypass list.
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        let os = RefCell::new(FakeWindows::new(proxy("left over")));
        assert!(enable_windows(&marker, &os).unwrap());
        assert!(recover_windows(&marker, &os).unwrap());
        assert_eq!(os.borrow().state, ProxyState { bypass: "left over".into(), ..Default::default() });

        let mut saved = vec![
            v(&["mac", "Wi-Fi", "web", "Yes", "127.0.0.1", "7890"]),
            v(&["mac", "Wi-Fi", "secure", "Yes", "corp.example", "3128"]),
            v(&["gnome", "org.gnome.system.proxy.http", "host", "'127.0.0.1'"]),
            v(&["gnome", "org.gnome.system.proxy.http", "port", "7890"]),
            v(&["gnome", "org.gnome.system.proxy", "mode", "'manual'"]),
            v(&["kde", "httpProxy", "http://127.0.0.1 7890"]),
            v(&["kde", "ProxyType", "1"]),
        ];
        disown(&mut saved, ADDRESS);
        assert_eq!(saved[0], v(&["mac", "Wi-Fi", "web", "No", "", "0"]));
        assert_eq!(saved[1], v(&["mac", "Wi-Fi", "secure", "Yes", "corp.example", "3128"]));
        assert_eq!(saved[4], v(&["gnome", "org.gnome.system.proxy", "mode", "'none'"]));
        assert_eq!(saved[6], v(&["kde", "ProxyType", "0"]));
        // Someone else's manual proxy stays switched on.
        let mut other = vec![
            v(&["gnome", "org.gnome.system.proxy.http", "host", "'corp.example'"]),
            v(&["gnome", "org.gnome.system.proxy.http", "port", "7890"]),
            v(&["gnome", "org.gnome.system.proxy", "mode", "'manual'"]),
        ];
        let before = other.clone();
        disown(&mut other, ADDRESS);
        assert_eq!(other, before);
    }

    #[test]
    fn an_interrupted_reconfiguration_can_restore_the_previous_proxy() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        let mut m = marker_for(ProxyState::default(), "new bypass");
        m.replacing = Some(Claim { server: ADDRESS.into(), bypass: Some("old bypass".into()) });
        m.write(&marker).unwrap();
        assert!(restore(&marker, false, |_| Ok(proxy("old bypass")), |state| { assert_eq!(state, &ProxyState::default()); Ok(()) }, remove_marker).unwrap());
    }

    struct FakeWindows {
        state: ProxyState,
        reads: usize,
        fail_read: Option<usize>,
        fail_writes: VecDeque<usize>,
        writes: usize,
    }

    impl FakeWindows {
        fn new(state: ProxyState) -> Self {
            Self { state, reads: 0, fail_read: None, fail_writes: VecDeque::new(), writes: 0 }
        }

        fn get(&mut self) -> Result<ProxyState, Error> {
            self.reads += 1;
            if self.fail_read == Some(self.reads) {
                return Err(Error::Other("interrupted read".into()));
            }
            Ok(self.state.clone())
        }

        fn set(&mut self, target: &ProxyState) -> Result<(), Error> {
            self.writes += 1;
            let fail_after = self.fail_writes.pop_front();
            for (written, value) in WINDOWS_VALUES.into_iter().enumerate() {
                if fail_after == Some(written) {
                    return Err(Error::Other("interrupted write".into()));
                }
                value.copy(&mut self.state, target);
            }
            Ok(())
        }
    }

    fn enable_windows(marker: &Path, os: &RefCell<FakeWindows>) -> Result<bool, Error> {
        let claim = Claim { server: ADDRESS.into(), bypass: Some("kova bypass".into()) };
        enable_with(marker, claim, true, |_| os.borrow_mut().get(), |state| os.borrow_mut().set(state), |_| {}, remove_marker)
    }

    fn recover_windows(marker: &Path, os: &RefCell<FakeWindows>) -> Result<bool, Error> {
        restore(marker, true, |_| os.borrow_mut().get(), |state| os.borrow_mut().set(state), remove_marker)
    }

    fn prior_windows_proxy() -> ProxyState {
        ProxyState { enabled: false, server: "corp.example:3128".into(), bypass: "old bypass".into(), ..Default::default() }
    }

    #[test]
    fn windows_failed_apply_rolls_back_each_partial_write() {
        for prefix in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("proxy.json");
            let previous = prior_windows_proxy();
            let os = RefCell::new(FakeWindows::new(previous.clone()));
            os.borrow_mut().fail_writes.push_back(prefix);
            assert!(enable_windows(&marker, &os).is_err());
            assert_eq!(os.borrow().state, previous);
            assert_eq!(os.borrow().writes, 2);
            assert!(!marker.exists());
        }
    }

    #[test]
    fn windows_recovery_resumes_an_interrupted_rollback() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        let previous = prior_windows_proxy();
        let os = RefCell::new(FakeWindows::new(previous.clone()));
        os.borrow_mut().fail_writes.extend([2, 1]);
        assert!(enable_windows(&marker, &os).is_err());
        assert_eq!(os.borrow().state, ProxyState { bypass: "kova bypass".into(), ..previous.clone() });
        assert!(marker.exists());
        assert!(recover_windows(&marker, &os).unwrap());
        assert_eq!(os.borrow().state, previous);
        assert!(!marker.exists());
    }

    #[test]
    fn windows_recovery_retries_after_a_failed_read() {
        for read in [2, 3] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("proxy.json");
            let previous = prior_windows_proxy();
            let os = RefCell::new(FakeWindows::new(previous.clone()));
            {
                let mut os = os.borrow_mut();
                os.fail_writes.push_back(2);
                os.fail_read = Some(read);
            }
            assert!(enable_windows(&marker, &os).is_err());
            assert!(marker.exists());
            assert_eq!(recover_windows(&marker, &os).unwrap(), read == 2);
            assert_eq!(os.borrow().state, previous);
            assert!(!marker.exists());
        }
    }

    #[test]
    fn windows_pending_write_does_not_claim_an_external_edit() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        let previous = prior_windows_proxy();
        let mut m = marker_for(previous.clone(), "kova bypass");
        m.windows_write = Some(WindowsWrite { from: previous.clone(), to: proxy("kova bypass") });
        m.write(&marker).unwrap();
        let external = ProxyState { server: ADDRESS.into(), bypass: "external bypass".into(), ..previous };
        let os = RefCell::new(FakeWindows::new(external.clone()));
        assert!(!recover_windows(&marker, &os).unwrap());
        assert_eq!(os.borrow().state, external);
        assert_eq!(os.borrow().writes, 0);
    }

    #[test]
    fn mac_recovery_restores_individual_routes_and_preserves_external_edits() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        let old_web = v(&["mac", "Wi-Fi", "web", "No", "", "0"]);
        let old_secure = v(&["mac", "Wi-Fi", "secure", "Yes", "corp.example", "3128"]);
        let old_socks = v(&["mac", "Wi-Fi", "socks", "No", "", "0"]);
        let old_bypass = v(&["mac", "Wi-Fi", "bypass", "corp.example"]);
        let old_ethernet_web = v(&["mac", "USB LAN", "web", "No", "", "0"]);
        let previous = ProxyState {
            saved: vec![old_web, old_secure.clone(), old_socks.clone(), old_bypass, old_ethernet_web.clone()],
            ..Default::default()
        };
        marker_for(previous, "localhost").write(&marker).unwrap();
        let web = v(&["mac", "Wi-Fi", "web", "Yes", "external.example", "8080"]);
        let bypass = v(&["mac", "Wi-Fi", "bypass", "external.example"]);
        let new_service = v(&["mac", "Ethernet", "web", "Yes", "127.0.0.1", "7890"]);
        let now = ProxyState {
            enabled: true,
            server: "external.example:8080".into(),
            saved: vec![
                web.clone(),
                v(&["mac", "Wi-Fi", "secure", "Yes", "127.0.0.1", "7890"]),
                v(&["mac", "Wi-Fi", "socks", "Yes", "127.0.0.1", "7890"]),
                bypass.clone(),
                v(&["mac", "USB LAN", "web", "Yes", "127.0.0.1", "7890"]),
                new_service.clone(),
            ],
            ..Default::default()
        };
        let os = RefCell::new(now);
        assert!(restore(&marker, false, |_| Ok(os.borrow().clone()), |target| {
            let mut os = os.borrow_mut();
            for entry in &target.saved {
                let current = os.saved.iter_mut().find(|current| current.get(..3) == entry.get(..3)).unwrap();
                current.clone_from(entry);
            }
            Ok(())
        }, remove_marker).unwrap());
        assert_eq!(os.into_inner().saved, [web, old_secure, old_socks, bypass, old_ethernet_web, new_service]);
        assert!(!marker.exists());
    }

    #[test]
    fn mac_recovery_resumes_after_restoring_a_disabled_routes_address() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        let previous = v(&["mac", "Wi-Fi", "secure", "No", "corp.example", "3128"]);
        marker_for(ProxyState { saved: vec![previous.clone()], ..Default::default() }, "localhost").write(&marker).unwrap();
        let os = RefCell::new(ProxyState {
            saved: vec![v(&["mac", "Wi-Fi", "secure", "Yes", "127.0.0.1", "7890"])],
            ..Default::default()
        });
        assert!(restore(&marker, false, |_| Ok(os.borrow().clone()), |target| {
            let mut os = os.borrow_mut();
            os.saved.clone_from(&target.saved);
            os.saved[0][3] = "Yes".into();
            Err(Error::Other("interrupted before disabling the route".into()))
        }, remove_marker).is_err());
        assert!(marker.exists());
        assert!(restore(&marker, false, |_| Ok(os.borrow().clone()), |target| {
            os.borrow_mut().saved.clone_from(&target.saved);
            Ok(())
        }, remove_marker).unwrap());
        assert_eq!(os.into_inner().saved, [previous]);
        assert!(!marker.exists());
    }

    #[test]
    fn linux_partial_apply_can_resume_without_overwriting_external_settings() {
        for (previous, external, mode) in [
            (
                vec![
                    v(&["gnome", "org.gnome.system.proxy.http", "host", "'corp.example'"]),
                    v(&["gnome", "org.gnome.system.proxy.https", "port", "3128"]),
                    v(&["gnome", "org.gnome.system.proxy", "mode", "'auto'"]),
                ],
                v(&["gnome", "org.gnome.system.proxy.https", "port", "8080"]),
                v(&["gnome", "org.gnome.system.proxy", "mode", "'manual'"]),
            ),
            (
                vec![
                    v(&["kde", "httpProxy", "http://corp.example 3128"]),
                    v(&["kde", "httpsProxy", "http://corp.example 3128"]),
                    v(&["kde", "ProxyType", "2"]),
                ],
                v(&["kde", "httpsProxy", "http://external.example 8080"]),
                v(&["kde", "ProxyType", "1"]),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("proxy.json");
            let os = RefCell::new(ProxyState { saved: previous.clone(), ..Default::default() });
            let claim = Claim { server: ADDRESS.into(), bypass: Some("localhost".into()) };
            assert!(enable_with(&marker, claim, false, |requested| {
                let mut state = os.borrow().clone();
                if !requested.is_empty() {
                    // The first key is temporarily unreadable during rollback.
                    state.saved.remove(0);
                }
                Ok(state)
            }, |target| {
                let entry = &target.saved[0];
                let mut os = os.borrow_mut();
                if same_setting(entry, &previous[0]) {
                    os.saved[0].clone_from(entry);
                    return Ok(());
                }
                assert!(same_setting(entry, &previous[1]));
                os.saved[1].clone_from(&external);
                os.saved[2].clone_from(&mode);
                Err(Error::Other("interrupted write".into()))
            }, |_| {}, remove_marker).is_err());
            assert!(marker.exists());
            assert_eq!(Marker::read(&marker).unwrap().unwrap().linux_attempted.unwrap().len(), 2);

            assert!(restore(&marker, false, |_| Ok(os.borrow().clone()), |target| {
                assert_eq!(target.saved, [previous[0].clone()]);
                os.borrow_mut().saved[0].clone_from(&target.saved[0]);
                Ok(())
            }, remove_marker).unwrap());
            assert_eq!(os.into_inner().saved, [previous[0].clone(), external, mode]);
            assert!(!marker.exists());
        }
    }

    #[test]
    fn mac_recovery_queries_disabled_services_and_keeps_unreadable_routes() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("proxy.json");
        let disabled_web = v(&["mac", "USB LAN", "web", "No", "", "0"]);
        let unreadable_socks = v(&["mac", "Wi-Fi", "socks", "No", "", "0"]);
        let previous = ProxyState { saved: vec![disabled_web.clone(), unreadable_socks.clone()], ..Default::default() };
        marker_for(previous, "localhost").write(&marker).unwrap();

        assert!(restore(&marker, false, |requested| {
            assert_eq!(requested, [disabled_web.clone(), unreadable_socks.clone()]);
            assert_eq!(mac_read_args(&requested[0]), Some(["-getwebproxy", "USB LAN"]));
            // USB LAN is absent from the active services but readable by its saved name.
            Ok(ProxyState { saved: vec![v(&["mac", "USB LAN", "web", "Yes", "127.0.0.1", "7890"])], ..Default::default() })
        }, |target| {
            assert_eq!(mac_restore(&target.saved), [v(&["-setwebproxystate", "USB LAN", "off"])]);
            Ok(())
        }, remove_marker).is_err());
        assert!(marker.exists());

        assert!(restore(&marker, false, |requested| {
            assert_eq!(requested, std::slice::from_ref(&unreadable_socks));
            Ok(ProxyState { saved: vec![v(&["mac", "Wi-Fi", "socks", "Yes", "127.0.0.1", "7890"])], ..Default::default() })
        }, |target| {
            assert_eq!(mac_restore(&target.saved), [v(&["-setsocksfirewallproxystate", "Wi-Fi", "off"])]);
            Ok(())
        }, remove_marker).unwrap());
        assert!(!marker.exists());
    }

    #[test]
    fn a_changed_native_proxy_route_breaks_the_claim() {
        for (before, after) in [
            (v(&["mac", "Wi-Fi", "secure", "Yes", "127.0.0.1", "7890"]), v(&["mac", "Wi-Fi", "secure", "No", "127.0.0.1", "7890"])),
            (v(&["gnome", "org.gnome.system.proxy.socks", "port", "7890"]), v(&["gnome", "org.gnome.system.proxy.socks", "port", "8080"])),
            (v(&["kde", "httpsProxy", "http://127.0.0.1 7890"]), v(&["kde", "httpsProxy", "http://127.0.0.1 8080"])),
        ] {
            assert!(matches(&[before], ADDRESS, ""));
            assert!(!matches(&[after], ADDRESS, ""));
        }
    }

    #[test]
    fn markers_from_before_keep_working() {
        // A marker written by an earlier Kova has no saved settings.
        let old: Marker = serde_json::from_str(r#"{"previous":{"enabled":false,"server":":","bypass":""},"ours":"127.0.0.1:7890"}"#).unwrap();
        assert!(old.previous.saved.is_empty());
        assert!(old.matching_claim(&proxy("unspecified bypass")).is_some());
        let text = serde_json::to_string(&ProxyState::default()).unwrap();
        assert!(!text.contains("saved"), "nothing extra where there is nothing saved: {text}");
    }
}

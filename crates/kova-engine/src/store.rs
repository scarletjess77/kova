//! On-disk state: settings, profiles and their contents.
//!
//! ```text
//! <root>/settings.json
//! <root>/profiles.json          index, in display order
//! <root>/profiles/<id>.txt      raw subscription body or local config
//! <root>/profiles/<id>.xray-approval  digest of the body approved on this device
//! <root>/cores/                 mihomo, xray, geodata
//! <root>/runtime/               generated configs, Mihomo home (cache.db, geodata)
//! ```

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use kova_core::compat::CorePreference;
use kova_core::options::RuntimeOptions;
use kova_core::subscription::{Format, UserInfo};
use serde::{Deserialize, Serialize};

use crate::Error;

#[derive(Debug, Clone)]
pub struct Paths {
    pub root: PathBuf,
}

impl Paths {
    pub fn new(root: impl Into<PathBuf>) -> std::io::Result<Self> {
        let p = Self { root: root.into() };
        for d in [p.profiles_dir(), p.cores_dir(), p.runtime_dir()] {
            std::fs::create_dir_all(d)?;
        }
        // Subscriptions are access keys: on Linux and macOS only the owner may read the
        // data folder (see `secret`).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&p.root, std::fs::Permissions::from_mode(0o700));
        }
        Ok(p)
    }

    /// A profile's content, opened (see [`crate::secret`]).
    pub fn read_body(&self, id: &str) -> std::io::Result<String> {
        let stored = std::fs::read_to_string(self.checked_body(id)?)?;
        crate::secret::open(&stored).ok_or_else(|| std::io::Error::other("this profile was saved on another computer or account and can't be opened here; add it again"))
    }

    /// Save a profile's content, sealed where the system allows.
    pub fn write_body(&self, id: &str, text: &str) -> std::io::Result<()> {
        write_atomic(&self.checked_body(id)?, crate::secret::seal(text)?.as_bytes())
    }

    /// Remove a profile's content, if it has any.
    pub fn remove_body(&self, id: &str) {
        if let Ok(path) = self.checked_body(id) {
            let _ = std::fs::remove_file(path);
        }
        let _ = self.clear_xray_approval(id);
    }

    pub(crate) fn approve_xray_body(&self, id: &str, body: &str) -> std::io::Result<()> {
        let digest = ring::digest::digest(&ring::digest::SHA256, body.as_bytes());
        write_atomic(&self.checked_body(id)?.with_extension("xray-approval"), digest.as_ref())
    }

    pub(crate) fn has_xray_approval(&self, id: &str, body: &str) -> bool {
        self.checked_body(id).and_then(|path| std::fs::read(path.with_extension("xray-approval"))).is_ok_and(|stored| {
            let digest = ring::digest::digest(&ring::digest::SHA256, body.as_bytes());
            stored == digest.as_ref()
        })
    }

    pub(crate) fn clear_xray_approval(&self, id: &str) -> std::io::Result<()> {
        match std::fs::remove_file(self.checked_body(id)?.with_extension("xray-approval")) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    /// Where the profile `id` keeps its content. An id is letters, digits, `-` and `_`,
    /// as Kova makes them: it becomes a file name, and one from outside (the window, a
    /// backup) must not be able to name a file anywhere else.
    fn checked_body(&self, id: &str) -> std::io::Result<PathBuf> {
        let plain = !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_');
        if !plain {
            return Err(std::io::Error::other("profile not found"));
        }
        Ok(self.profile_body(id))
    }
    pub fn settings(&self) -> PathBuf {
        self.root.join("settings.json")
    }
    pub fn profiles_index(&self) -> PathBuf {
        self.root.join("profiles.json")
    }
    pub fn profiles_dir(&self) -> PathBuf {
        self.root.join("profiles")
    }
    pub fn profile_body(&self, id: &str) -> PathBuf {
        self.profiles_dir().join(format!("{id}.txt"))
    }
    pub fn cores_dir(&self) -> PathBuf {
        self.root.join("cores")
    }
    pub fn runtime_dir(&self) -> PathBuf {
        self.root.join("runtime")
    }
    /// Sites smart routing learned.
    pub fn learned(&self) -> PathBuf {
        self.root.join("learned.json")
    }
    /// Marker written while Kova owns the system proxy, so a crash can be undone.
    pub fn proxy_marker(&self) -> PathBuf {
        self.runtime_dir().join("system-proxy.json")
    }
}

/// Write via a temp file and rename, so a crash never leaves half a file. The data is
/// on disk before the rename: otherwise a power cut can leave the new name pointing at
/// an empty file.
pub fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = temp_path(path);
    let written = std::fs::File::create(&tmp).and_then(|mut f| {
        f.write_all(data)?;
        f.sync_all()
    });
    written.and_then(|_| std::fs::rename(&tmp, path)).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A temporary name beside `path` that no concurrent writer will also pick.
pub fn temp_path(path: &Path) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let name = path.file_name().map(|f| f.to_string_lossy().to_string()).unwrap_or_default();
    path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()))
}

// Legacy load returns a plain value, so remember which files yielded a fallback
// across Paths instances. Only a successful load makes that file writable again.
static NEEDS_RELOAD: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

fn state_key(path: &Path) -> PathBuf {
    // The file itself may be locked or missing.
    std::path::absolute(path).unwrap_or_else(|_| path.to_owned())
}

fn require_reload(path: &Path) {
    let key = state_key(path);
    NEEDS_RELOAD.lock().unwrap().insert(key);
}

fn loaded(path: &Path) {
    let key = state_key(path);
    NEEDS_RELOAD.lock().unwrap().remove(&key);
}

fn check_writable(path: &Path) -> Result<(), Error> {
    let key = state_key(path);
    if NEEDS_RELOAD.lock().unwrap().contains(&key) {
        return Err(Error::Other(format!("Reload {} before saving after a failed load", path.display())));
    }
    Ok(())
}

/// The learned cache is disposable even when it cannot be read or moved aside.
pub(crate) fn read_json<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> T {
    load_json(path, std::fs::read(path)).unwrap_or_default()
}

fn read_state<T: for<'de> Deserialize<'de> + Default>(path: &Path) -> std::io::Result<T> {
    let bytes = std::fs::read(path);
    #[cfg(windows)]
    let bytes = {
        let mut result = bytes;
        for delay in [25, 50, 100] {
            // ERROR_SHARING_VIOLATION can clear while another handle closes.
            if !matches!(&result, Err(e) if e.raw_os_error() == Some(32)) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(delay));
            result = std::fs::read(path);
        }
        result
    };
    load_json(path, bytes)
}

/// Only a missing file or a successfully preserved damaged file permits defaults.
fn load_json<T: for<'de> Deserialize<'de> + Default>(path: &Path, bytes: std::io::Result<Vec<u8>>) -> std::io::Result<T> {
    let bytes = match bytes {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(T::default()),
        Err(e) => return Err(e),
    };
    match serde_json::from_slice(&bytes) {
        Ok(value) => Ok(value),
        Err(e) => {
            let name = path.file_name().unwrap_or_default().to_string_lossy();
            let aside = path.with_file_name(format!("{name}.broken"));
            std::fs::rename(path, &aside)?;
            tracing::warn!("{} is damaged ({e}), kept as {}", path.display(), aside.display());
            Ok(T::default())
        }
    }
}

pub(crate) fn write_json<T: Serialize>(path: &Path, v: &T) -> Result<(), Error> {
    write_atomic(path, &serde_json::to_vec_pretty(v).expect("serialisable"))?;
    Ok(())
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Light,
    System,
    Oled,
    Dim,
    Warm,
    Contrast,
    Night,
    Nord,
    Catppuccin,
    Dracula,
    Gruvbox,
    Solarized,
    /// Last, because it also stands in for a theme a later version added, so the
    /// settings still load after going back to an older Kova.
    #[default]
    #[serde(other)]
    Dark,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub core: RuntimeOptions,
    pub system_proxy: bool,
    pub proxy_bypass: String,
    pub active_profile: Option<String>,
    pub connect_on_launch: bool,
    pub start_minimized: bool,
    pub launch_at_login: bool,
    pub theme: Theme,
    /// Interface language: "system" (follow the system), "en", "ru", "fa" or "zh".
    pub language: String,
    /// Node chosen for Xray-fronted profiles (`None` = Auto).
    pub xray_selection: Option<String>,
    /// Chosen member per `profile-id/group`, re-applied after every start.
    pub selections: std::collections::HashMap<String, String>,
    /// Sites the user added to the site check, as URLs.
    pub check_sites: Vec<String>,
    /// Look for a new Kova version on launch.
    pub check_updates: bool,
    /// Also update to beta versions (pre-releases). On by default in a beta build.
    pub beta_updates: bool,
    /// Android: which apps go through the VPN.
    pub vpn_apps: VpnApps,
    /// Move to the fastest working node when the chosen one stops answering.
    pub auto_switch: bool,
    /// A random value made once per install and sent to subscription servers, which
    /// count devices by it. Not derived from the hardware.
    pub device_id: String,
    /// Android: the server (or group) of the main group to use on mobile data, where
    /// whitelists apply; Wi-Fi keeps the one chosen as usual. `None`: the same on both.
    pub mobile_server: Option<String>,
    /// Beta, desktop. When the connection drops on its own, keep the system proxy pointed
    /// at Kova so apps go offline instead of around it, and reconnect. Only Disconnect or
    /// a restored connection lifts it.
    pub kill_switch: bool,
    /// Desktop, Mihomo. On the user's disconnect, keep the core for the connections that
    /// go direct until they end (see `Engine::disconnect`).
    pub keep_direct: bool,
    /// The longest the core stays for them, in minutes (1 to 60).
    pub keep_direct_minutes: u32,
    /// Profiles left out of the combined list (see `engine::COMBINED`); new ones join it.
    pub combined_skip: Vec<String>,
    /// The interface's layout for phones and for desktops (tabs and Dashboard cards: order
    /// and which show). Only the interface reads it; kept here so backups carry it.
    pub layout: serde_json::Value,
    /// The user's look over the theme (colours, font, size, corners, borders, card
    /// transparency, density). Only the interface reads it.
    pub look: serde_json::Value,
    /// Servers the user starred, as `<profile id>/<server name>`. The interface sorts and
    /// filters by it; kept here so backups carry it.
    pub favorites: Vec<String>,
}

/// Which apps the Android VPN covers, by package name.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VpnApps {
    pub mode: VpnAppsMode,
    pub apps: Vec<String>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum VpnAppsMode {
    /// Every app.
    #[default]
    All,
    /// Only the listed apps.
    Only,
    /// Every app but the listed ones.
    Except,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            core: RuntimeOptions::default(),
            system_proxy: true,
            proxy_bypass: "localhost;127.*;10.*;172.16.*;172.17.*;172.18.*;172.19.*;172.2*;172.30.*;172.31.*;192.168.*;*.local;<local>".into(),
            active_profile: None,
            connect_on_launch: false,
            start_minimized: false,
            launch_at_login: false,
            theme: Theme::Dark,
            language: "system".into(),
            xray_selection: None,
            selections: Default::default(),
            check_sites: Vec::new(),
            check_updates: true,
            beta_updates: env!("CARGO_PKG_VERSION").contains('-'),
            vpn_apps: VpnApps::default(),
            auto_switch: true,
            device_id: String::new(),
            mobile_server: None,
            kill_switch: false,
            keep_direct: false,
            keep_direct_minutes: 10,
            combined_skip: Vec::new(),
            layout: serde_json::Value::Null,
            look: serde_json::Value::Null,
            favorites: Vec::new(),
        }
    }
}

impl Settings {
    /// On failure, return temporary settings without writing them to disk.
    pub fn load(paths: &Paths) -> Self {
        Self::try_load(paths).unwrap_or_else(|_| {
            require_reload(&paths.settings());
            let mut settings = Self::default();
            settings.fill_missing_ids();
            settings
        })
    }

    pub(crate) fn try_load(paths: &Paths) -> Result<Self, Error> {
        let path = paths.settings();
        let mut settings: Self = read_state(&path)?;
        if settings.fill_missing_ids() {
            // Persist only the freshly read state before lifting any save block.
            write_json(&path, &settings)?;
        }
        loaded(&path);
        Ok(settings)
    }

    fn fill_missing_ids(&mut self) -> bool {
        let mut changed = false;
        for value in [&mut self.core.secret, &mut self.core.local_password, &mut self.device_id] {
            if value.is_empty() {
                *value = uuid::Uuid::new_v4().simple().to_string();
                changed = true;
            }
        }
        changed
    }

    pub fn save(&self, paths: &Paths) -> Result<(), Error> {
        let path = paths.settings();
        check_writable(&path)?;
        write_json(&path, self)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Source {
    Remote {
        url: String,
        /// User-supplied alternatives, tried in order after the primary address.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        backup_urls: Vec<String>,
        #[serde(default)]
        user_agent: Option<String>,
        /// Hours between automatic updates; 0 = off.
        #[serde(default = "twelve")]
        update_hours: u32,
        #[serde(default = "yes")]
        via_proxy: bool,
        /// Headers sent with every update, for providers that need one of their own
        /// (a token, a client name). Values can be access keys: sealed on disk.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        headers: Vec<Header>,
    },
    Local,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Header {
    pub name: String,
    pub value: String,
}

impl Header {
    /// What is wrong with the header, if anything: a name HTTP can carry, a value on one line.
    pub fn problem(&self) -> Option<&'static str> {
        let name = self.name.trim();
        if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b)) {
            return Some("a header name is letters, digits and - only");
        }
        if self.value.contains(['\r', '\n']) {
            return Some("a header value is one line");
        }
        None
    }
}

fn twelve() -> u32 {
    12
}
fn yes() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub source: Source,
    pub format: Format,
    #[serde(default)]
    pub core: CorePreference,
    #[serde(default)]
    pub node_count: usize,
    #[serde(default)]
    pub usage: Option<UserInfo>,
    /// Unix seconds of the last successful update or edit.
    #[serde(default)]
    pub updated_at: i64,
    #[serde(default)]
    pub warnings: Vec<String>,
    #[serde(default)]
    pub support_url: Option<String>,
    /// The provider's latest message, from the last update.
    #[serde(default)]
    pub announce: Option<String>,
}

impl Profile {
    /// The index is public metadata, including on load and backup restore.
    pub(crate) fn sanitize_metadata(&mut self) -> bool {
        let mut changed = false;
        if self.format == Format::Links {
            for warning in &mut self.warnings {
                if let Some(message) = crate::secret::legacy_link_warning(warning) {
                    *warning = message.into();
                    changed = true;
                }
            }
        }
        // A primary response can echo an unused mirror, and vice versa.
        if let Source::Remote { url, backup_urls, .. } = &self.source {
            for address in std::iter::once(url).chain(backup_urls) {
                let Ok(address) = reqwest::Url::parse(address.trim()) else { continue };
                // Older versions accepted the download URL as a profile title.
                // Keep ordinary names and use only the primary host for a replacement.
                if self.name.contains("://") && crate::secret::reflects_address(&self.name, &address) {
                    self.name = reqwest::Url::parse(url.trim()).ok()
                        .and_then(|primary| primary.host_str().map(str::to_owned))
                        .unwrap_or_else(|| "Subscription".into());
                    changed = true;
                }
                for field in [&mut self.support_url, &mut self.announce] {
                    if field.as_deref().is_some_and(|text| crate::secret::reflects_address(text, &address)) {
                        *field = None;
                        changed = true;
                    }
                }
            }
        }
        changed
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct ProfileIndex {
    pub profiles: Vec<Profile>,
}

const BACKUP_ALERT: &str = "A backup address could not be decrypted. Add it again";
const PRIMARY_ALERT: &str = "The subscription address was saved on another computer or account and can't be opened here; add the profile again";

impl ProfileIndex {
    /// The profiles, with subscription addresses opened (see [`crate::secret`]).
    /// On failure, return an empty index in memory only.
    pub fn load(paths: &Paths) -> Self {
        Self::try_load(paths).unwrap_or_else(|_| {
            require_reload(&paths.profiles_index());
            Self::default()
        })
    }

    pub(crate) fn try_load(paths: &Paths) -> Result<Self, Error> {
        // A different account may be unable to open some secrets. Keep the
        // original sources for automatic rewrites, including every mirror slot.
        let mut stored: Self = read_state(&paths.profiles_index())?;
        let mut idx = Self { profiles: stored.profiles.clone() };
        let mut rewrite = false;
        for (p, original) in idx.profiles.iter_mut().zip(&mut stored.profiles) {
            let mut unreadable_primary = false;
            let mut unreadable_backup = false;
            if let Source::Remote { url, backup_urls, headers, .. } = &mut p.source {
                let count = backup_urls.len();
                backup_urls.retain_mut(|backup| {
                    rewrite |= crate::secret::available() && !crate::secret::is_sealed(backup);
                    let Some(opened) = crate::secret::open(backup) else { return false };
                    *backup = opened;
                    true
                });
                unreadable_backup = backup_urls.len() != count;
                for h in headers.iter_mut() {
                    rewrite |= crate::secret::available() && !crate::secret::is_sealed(&h.value);
                    h.value = crate::secret::open(&h.value).unwrap_or_default();
                }
                rewrite |= crate::secret::available() && !url.is_empty() && !crate::secret::is_sealed(url);
                match crate::secret::open(url) {
                    Some(u) => *url = u,
                    None => {
                        url.clear();
                        unreadable_primary = true;
                    }
                }
            }
            if unreadable_primary || unreadable_backup {
                // Reflections cannot be ruled out for addresses we couldn't open.
                if p.name.contains("://") {
                    p.name = "Subscription".into();
                }
                p.support_url = None;
                p.announce = None;
            }
            if p.sanitize_metadata() || p.name != original.name || p.support_url != original.support_url || p.announce != original.announce {
                original.name.clone_from(&p.name);
                original.warnings.clone_from(&p.warnings);
                original.support_url.clone_from(&p.support_url);
                original.announce.clone_from(&p.announce);
                rewrite = true;
            }
            // These alerts describe this account only. Keep them out of the rewrite.
            for (failed, alert) in [
                (unreadable_backup, BACKUP_ALERT),
                (unreadable_primary, PRIMARY_ALERT),
            ] {
                if failed && !p.warnings.iter().any(|w| w == alert) {
                    p.warnings.insert(0, alert.into());
                }
            }
        }
        // Saved before sealing: seal now. Each profile's content on its own, so profiles
        // made of pasted servers (no address) are sealed too.
        if crate::secret::available() {
            for p in &idx.profiles {
                if let Ok(body) = std::fs::read_to_string(paths.profile_body(&p.id))
                    && !crate::secret::is_sealed(&body) {
                        let _ = paths.write_body(&p.id, &body);
                    }
            }
        }
        if rewrite {
            let _ = stored.save_with(paths, &Self::default(), |value| {
                if crate::secret::is_sealed(value) { Ok(value.to_owned()) } else { crate::secret::seal(value) }
            });
        }
        loaded(&paths.profiles_index());
        Ok(idx)
    }

    /// Called under the profiles write lock. Keep the original bytes until the
    /// index has committed, so rollback needs no decryption, sealing or new data
    /// allocation on a full disk. A missing body can be repaired by an update.
    pub(crate) fn save_update(&self, paths: &Paths, id: &str, body: &str) -> Result<(), Error> {
        use std::fs;
        let path = paths.checked_body(id)?;
        let previous = temp_path(&path);
        let had_body = match fs::hard_link(&path, &previous) {
            Ok(()) => true,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            // Some filesystems do not support hard links.
            Err(_) => {
                let mut src = fs::File::open(&path)?;
                let mut dst = fs::File::create_new(&previous)?;
                if let Err(e) = std::io::copy(&mut src, &mut dst).and_then(|_| dst.sync_all()) {
                    drop(dst);
                    let _ = fs::remove_file(&previous);
                    return Err(e.into());
                }
                true
            }
        };
        if let Err(error) = paths.write_body(id, body) {
            if had_body {
                let _ = fs::remove_file(&previous);
            }
            return Err(error.into());
        }
        if let Err(error) = self.save(paths) {
            let rollback = if had_body { fs::rename(&previous, &path) } else { fs::remove_file(&path) };
            if let Err(e) = rollback {
                return Err(Error::Other(format!("Could not save the profile index ({error}) or restore the previous body ({e})")));
            }
            return Err(error);
        }
        if had_body {
            let _ = fs::remove_file(&previous);
        }
        Ok(())
    }

    /// Save the profiles with subscription addresses sealed.
    pub fn save(&self, paths: &Paths) -> Result<(), Error> {
        check_writable(&paths.profiles_index())?;
        let previous = match std::fs::read(paths.profiles_index()) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(std::io::Error::other)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        self.save_with(paths, &previous, crate::secret::seal)
    }

    fn save_with(&self, paths: &Paths, previous: &Self, seal: impl Fn(&str) -> std::io::Result<String>) -> Result<(), Error> {
        let mut sealed = Self { profiles: self.profiles.clone() };
        for (p, current) in sealed.profiles.iter_mut().zip(&self.profiles) {
            p.sanitize_metadata();
            p.warnings.retain(|w| w != BACKUP_ALERT && w != PRIMARY_ALERT);
            if let Source::Remote { url, backup_urls, headers, .. } = &mut p.source {
                for address in std::iter::once(url).chain(backup_urls) {
                    if !address.is_empty() {
                        *address = seal(address)?;
                    }
                }
                for h in headers.iter_mut() {
                    h.value = seal(&h.value)?;
                }
                if let Some(old) = previous.get(&p.id) {
                    preserve_unreadable(&mut p.source, &current.source, &old.source);
                }
            }
        }
        write_json(&paths.profiles_index(), &sealed)
    }
    pub fn get(&self, id: &str) -> Option<&Profile> {
        self.profiles.iter().find(|p| p.id == id)
    }
    pub fn get_mut(&mut self, id: &str) -> Option<&mut Profile> {
        self.profiles.iter_mut().find(|p| p.id == id)
    }
}

/// Restore only in the disk copy. UI and portable backups keep the opened view.
fn preserve_unreadable(disk: &mut Source, current: &Source, previous: &Source) {
    use crate::secret::open;
    let Source::Remote { url, backup_urls, headers, .. } = current else { return };
    let Source::Remote { url: old_url, backup_urls: mirrors, headers: old_headers, .. } = previous else { return };
    let Source::Remote { url: saved_url, backup_urls: saved_mirrors, headers: saved_headers, .. } = disk else { return };
    if !url.is_empty() && mirrors.len() <= backup_urls.len() && headers.iter().all(|h| !h.value.is_empty()) {
        return;
    }
    match open(old_url) {
        None if url.is_empty() => saved_url.clone_from(old_url),
        None => return,
        Some(old) if old != *url => {
            let (Ok(a), Ok(b)) = (reqwest::Url::parse(&old), reqwest::Url::parse(url)) else { return };
            if a.origin() != b.origin() {
                return;
            }
        }
        Some(_) => {}
    }
    for ((h, old), saved) in headers.iter().zip(old_headers).zip(saved_headers) {
        if h.name == old.name && h.value.is_empty() && open(&old.value).is_none() {
            saved.value.clone_from(&old.value);
        }
    }
    // A changed visible list replaces the mirrors. Otherwise restore hidden slots in order.
    if mirrors.len() > backup_urls.len() {
        let opened: Vec<_> = mirrors.iter().map(|m| open(m)).collect();
        if opened.iter().flatten().eq(backup_urls) {
            for (i, value) in opened.iter().enumerate() {
                if value.is_none() {
                    saved_mirrors.insert(i, mirrors[i].clone());
                }
            }
        }
    }
}

pub fn now() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn favorites_default_to_none_and_survive_a_round_trip() {
        let old: Settings = serde_json::from_str(r#"{"language": "en"}"#).unwrap();
        assert!(old.favorites.is_empty());
        let s = Settings { favorites: vec!["abc123/NL-01".into()], ..Default::default() };
        let back: Settings = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.favorites, s.favorites);
    }

    #[test]
    fn a_profiles_id_can_only_name_its_own_file() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        paths.write_body("0a1b2c3d4e5f", "vless://example").unwrap();
        assert_eq!(paths.read_body("0a1b2c3d4e5f").unwrap(), "vless://example");
        std::fs::write(dir.path().join("settings.txt"), "outside").unwrap();
        for id in ["../settings", "..\\settings", "a/b", "a.b", "", "C:x"] {
            assert!(paths.read_body(id).is_err() && paths.write_body(id, "x").is_err(), "{id:?}");
            paths.remove_body(id);
        }
        assert_eq!(std::fs::read_to_string(dir.path().join("settings.txt")).unwrap(), "outside");
        paths.remove_body("0a1b2c3d4e5f");
        assert!(paths.read_body("0a1b2c3d4e5f").is_err());
    }

    #[test]
    fn first_launch_persists_identity_and_starts_without_profiles() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let first = Settings::load(&paths);
        assert!(!first.device_id.is_empty());
        assert_eq!(Settings::load(&paths).device_id, first.device_id);
        assert!(ProfileIndex::load(&paths).profiles.is_empty());
    }

    #[test]
    fn denied_read_is_not_a_first_launch() {
        let denied = std::io::ErrorKind::PermissionDenied;
        let result = load_json::<Settings>(Path::new("settings.json"), Err(denied.into()));
        assert_eq!(result.unwrap_err().kind(), denied);
    }

    #[test]
    fn damaged_state_must_be_preserved_before_using_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        for path in [paths.settings(), paths.profiles_index()] {
            std::fs::write(&path, b"{").unwrap();
            std::fs::create_dir(path.with_extension("json.broken")).unwrap();
        }
        assert!(Settings::try_load(&paths).is_err());
        assert!(ProfileIndex::try_load(&paths).is_err());
        assert_eq!(std::fs::read(paths.settings()).unwrap(), b"{");
        assert_eq!(std::fs::read(paths.profiles_index()).unwrap(), b"{");
    }

    #[test]
    fn failed_legacy_load_blocks_only_that_file_until_reloaded() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let aside = paths.settings().with_extension("json.broken");
        std::fs::write(paths.settings(), b"{").unwrap();
        std::fs::create_dir(&aside).unwrap();
        let fallback = Settings::load(&paths);
        assert!(!fallback.core.secret.is_empty());
        assert_eq!(fallback.language, "system");

        ProfileIndex::default().save(&paths).unwrap();
        let other = Paths::new(dir.path().join("other")).unwrap();
        Settings::load(&other).save(&other).unwrap();
        std::fs::remove_dir(&aside).unwrap();
        assert!(fallback.save(&paths).is_err());
        assert_eq!(std::fs::read(paths.settings()).unwrap(), b"{");

        let recovered = Settings::try_load(&paths).unwrap();
        assert_eq!(std::fs::read(aside).unwrap(), b"{");
        recovered.save(&paths).unwrap();
    }

    #[cfg(windows)]
    #[test]
    fn sharing_violation_preserves_state_until_retry() {
        use std::io::Read;
        use std::os::windows::fs::OpenOptionsExt;

        fn check_lock<T>(
            paths: &Paths,
            path: PathBuf,
            load: impl Fn(&Paths) -> T,
            save: impl Fn(&T, &Paths) -> Result<(), Error>,
        ) {
            let before = std::fs::read(&path).unwrap();
            // Deny reads but allow writes and replacement, as in the reset case.
            let mut lock = std::fs::File::options().read(true).share_mode(6).open(&path).unwrap();
            let fallback = load(paths);
            assert!(save(&fallback, paths).is_err());
            assert!(matches!(crate::Engine::new(&paths.root), Err(Error::Io(e)) if e.raw_os_error() == Some(32)));
            // A replacement would be readable even while the old handle is locked.
            assert_eq!(std::fs::read(&path).unwrap_err().raw_os_error(), Some(32));
            let mut held = Vec::new();
            lock.read_to_end(&mut held).unwrap();
            assert_eq!(held, before);
            drop(lock);
            let retry = Paths::new(&paths.root).unwrap();
            assert!(save(&fallback, &retry).is_err());
            assert_eq!(std::fs::read(&path).unwrap(), before);
            let reopened = load(&retry);
            save(&reopened, paths).unwrap();
        }

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let mut settings = Settings::load(&paths);
        settings.language = "ru".into();
        settings.save(&paths).unwrap();
        ProfileIndex::default().save(&paths).unwrap();

        check_lock(&paths, paths.settings(), Settings::load, Settings::save);
        check_lock(&paths, paths.profiles_index(), ProfileIndex::load, ProfileIndex::save);
        let reopened = Settings::try_load(&paths).unwrap();
        assert_eq!(reopened.device_id, settings.device_id);
        assert_eq!(reopened.language, "ru");
        assert!(ProfileIndex::try_load(&paths).unwrap().profiles.is_empty());
    }

    #[test]
    fn a_damaged_file_is_kept_aside_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        std::fs::write(paths.profiles_index(), b"{\"profiles\": [{\"id\": \"abc").unwrap();
        let idx = ProfileIndex::load(&paths);
        assert!(idx.profiles.is_empty());
        assert!(!paths.profiles_index().exists());
        let aside = dir.path().join("profiles.json.broken");
        assert_eq!(std::fs::read(&aside).unwrap(), b"{\"profiles\": [{\"id\": \"abc");

        // The next save writes a fresh file and leaves the damaged one alone.
        idx.save(&paths).unwrap();
        assert!(paths.profiles_index().exists());
        assert!(aside.exists());
        // A good file is read as it is and not moved.
        let _ = ProfileIndex::load(&paths);
        assert!(paths.profiles_index().exists());
    }

    #[test]
    fn subscriptions_are_sealed_on_disk_and_old_files_are_sealed_on_load() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let url = "https://sub.example.com/T0kenForTests123";
        let backup = "https://mirror.example.com/BackupToken123";
        let body = "vless://b831381d-6324-4d53-ad4f-8cda48b30811@203.0.113.1:443#A";
        // As an older Kova left them: plain text.
        let profile = Profile {
            id: "p1".into(),
            name: "P".into(),
            source: Source::Remote { url: url.into(), backup_urls: vec![backup.into()], user_agent: None, update_hours: 12, via_proxy: true, headers: Vec::new() },
            format: kova_core::subscription::Format::Links,
            core: Default::default(),
            node_count: 1,
            usage: None,
            updated_at: 0,
            warnings: vec![],
            support_url: None,
            announce: None,
        };
        let pasted = Profile { id: "p2".into(), source: Source::Local, ..profile.clone() };
        write_json(&paths.profiles_index(), &ProfileIndex { profiles: vec![profile, pasted] }).unwrap();
        std::fs::write(paths.profile_body("p1"), body).unwrap();
        std::fs::write(paths.profile_body("p2"), body).unwrap();

        let idx = ProfileIndex::load(&paths);
        assert!(matches!(&idx.profiles[0].source, Source::Remote { url: u, backup_urls, .. } if u == url && backup_urls == &[backup]));
        assert_eq!(paths.read_body("p1").unwrap(), body);
        assert_eq!(paths.read_body("p2").unwrap(), body);
        if crate::secret::available() {
            let on_disk = std::fs::read_to_string(paths.profiles_index()).unwrap()
                + &std::fs::read_to_string(paths.profile_body("p1")).unwrap()
                + &std::fs::read_to_string(paths.profile_body("p2")).unwrap();
            assert!(!on_disk.contains("T0kenForTests123") && !on_disk.contains("BackupToken123") && !on_disk.contains("b831381d"), "{on_disk}");
        }
    }

    #[test]
    fn reflected_titles_use_the_primary_host_and_keep_unrelated_names() {
        let primary = "https://user:password@sub.example/private";
        let mirror = "https://mirror.example/sub?token=mirror-secret";
        let mut profile: Profile = serde_json::from_value(serde_json::json!({
            "id":"p1", "name":primary, "format":"links",
            "source":{"kind":"remote", "url":primary, "backup_urls":[mirror]}
        })).unwrap();
        for title in [primary, "Plan https://MIRROR.example:443/sub?token=mirror-secret#label"] {
            profile.name = title.into();
            assert!(profile.sanitize_metadata());
            assert_eq!(profile.name, "sub.example");
            assert!(!profile.sanitize_metadata());
        }
        for title in ["Home plan", "sub.example", "Help https://mirror.example/help"] {
            profile.name = title.into();
            assert!(!profile.sanitize_metadata());
            assert_eq!(profile.name, title);
        }
    }

    #[test]
    fn unreadable_addresses_redact_url_titles_without_changing_plain_names() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let hidden = "kova-sealed:v1:!unreadable";
        for (primary, backups, alert) in [
            (hidden, vec![], PRIMARY_ALERT),
            ("https://sub.example/sub", vec![hidden], BACKUP_ALERT),
        ] {
            for (name, expected) in [
                ("https://unknown.example/private-token", "Subscription"),
                ("Plan (HTTPS://unknown.example/private-token)", "Subscription"),
                ("Home plan", "Home plan"),
            ] {
                let index = serde_json::json!({"profiles":[{
                    "id":"p1", "name":name, "format":"links",
                    "source":{"kind":"remote", "url":primary, "backup_urls":backups}
                }]});
                write_json(&paths.profiles_index(), &index).unwrap();
                for _ in 0..2 {
                    let loaded = ProfileIndex::load(&paths);
                    assert_eq!(loaded.profiles[0].name, expected);
                    assert_eq!(loaded.profiles[0].warnings, [alert]);
                    let saved = std::fs::read_to_string(paths.profiles_index()).unwrap();
                    assert!(saved.contains(hidden));
                    assert!(!saved.contains("private-token"));
                    let stored: ProfileIndex = serde_json::from_str(&saved).unwrap();
                    assert_eq!(stored.profiles[0].name, expected);
                    assert!(stored.profiles[0].warnings.is_empty());
                }
            }
        }
    }

    #[test]
    fn loading_rewrites_private_metadata_but_preserves_other_warnings() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let mirror = "https://mirror.example/sub?token=mirror-secret";
        let valid = "Line 4: invalid Mieru link: full mieru:// profiles are unsupported. Use a simple mierus:// link";
        let index = serde_json::json!({"profiles":[
            {"id":"p1", "name":mirror, "format":"links",
             "source":{"kind":"remote", "url":"https://sub.example", "backup_urls":[mirror]},
             "support_url":mirror, "announce":format!("Switch to {mirror} now"),
             "warnings":[
                 "socks://user:old-secret@host:bad: invalid SOCKS link: bad port `old-secret`",
                 "old-secret://something: unsupported link type `old-secret`",
                 "old-secret…: not a share link", valid, "+12 more skipped lines"
             ]},
            {"id":"p2", "name":"Local", "format":"links", "source":{"kind":"local"},
             "warnings":["trojan://old-secret@host:0: invalid Trojan link: bad port `x`", "Line 3: not a share link", "Keep this warning"]}
        ]});
        write_json(&paths.profiles_index(), &index).unwrap();
        let idx = ProfileIndex::load(&paths);
        let remote = &idx.profiles[0];
        assert_eq!(remote.name, "sub.example");
        assert!(remote.support_url.is_none() && remote.announce.is_none());
        assert_eq!(remote.warnings, ["Invalid share link", "Unsupported link type", "Not a share link", valid, "+12 more skipped lines"]);
        assert_eq!(idx.profiles[1].warnings, ["Invalid share link", "Line 3: not a share link", "Keep this warning"]);
        let saved = std::fs::read_to_string(paths.profiles_index()).unwrap();
        assert!(!saved.contains("old-secret"));
        let stored: ProfileIndex = serde_json::from_str(&saved).unwrap();
        assert_eq!(stored.profiles[0].name, "sub.example");
        assert!(stored.profiles[0].support_url.is_none() && stored.profiles[0].announce.is_none());
        assert_eq!(ProfileIndex::load(&paths).profiles, idx.profiles);
    }

    #[test]
    fn migration_and_unrelated_saves_preserve_unreadable_secrets_and_keep_alerts_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let primary = "kova-sealed:v1:!primary";
        let backup = "kova-sealed:v1:!backup";
        let header = "kova-sealed:v1:!header";
        let mirror = "https://mirror.example/sub";
        let index = serde_json::json!({"profiles":[{
            "id":"p1", "name":"Test", "format":"links",
            "source":{"kind":"remote", "url":primary, "backup_urls":[backup, mirror],
                      "headers":[{"name":"X-Token", "value":header}]},
            "warnings":["socks://user:old-secret@host:x: invalid SOCKS link: bad port `x`", "Keep this warning"]
        }]});
        write_json(&paths.profiles_index(), &index).unwrap();

        for rename in [false, true] {
            let mut loaded = ProfileIndex::load(&paths);
            if rename {
                loaded.profiles[0].name = "Renamed".into();
                loaded.save(&paths).unwrap();
            }
            let p = &loaded.profiles[0];
            assert!(!serde_json::to_string(p).unwrap().contains("kova-sealed:"));
            let Source::Remote { url, backup_urls, headers, .. } = &p.source else { unreachable!() };
            assert!(url.is_empty() && headers[0].value.is_empty());
            assert_eq!(backup_urls, &[mirror]);
            assert_eq!(p.warnings.len(), 4);
            assert!(p.warnings[0].starts_with("The subscription address"));
            assert!(p.warnings[1].starts_with("A backup address"));
            assert_eq!(p.warnings[2..], ["Invalid share link", "Keep this warning"]);

            let saved: ProfileIndex = read_json(&paths.profiles_index());
            let p = &saved.profiles[0];
            let Source::Remote { url, backup_urls, headers, .. } = &p.source else { unreachable!() };
            assert_eq!(url, primary);
            assert_eq!(backup_urls.len(), 2);
            assert_eq!(backup_urls[0], backup);
            assert_eq!(crate::secret::open(&backup_urls[1]).as_deref(), Some(mirror));
            assert_eq!(crate::secret::is_sealed(&backup_urls[1]), crate::secret::available());
            assert_eq!(headers[0].value, header);
            assert_eq!(p.warnings, ["Invalid share link", "Keep this warning"]);
            assert_eq!(p.name, loaded.profiles[0].name);
        }

        let mut edited = ProfileIndex::load(&paths);
        let Source::Remote { backup_urls, headers, .. } = &mut edited.profiles[0].source else { unreachable!() };
        backup_urls.clear();
        headers[0].value = "replacement".into();
        edited.save(&paths).unwrap();
        assert_eq!(ProfileIndex::load(&paths).profiles[0].source, edited.profiles[0].source);
        let saved = std::fs::read_to_string(paths.profiles_index()).unwrap();
        assert!(saved.contains(primary) && !saved.contains(backup) && !saved.contains(header));
    }

    #[test]
    fn sealing_failure_leaves_the_previous_index_intact() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let idx: ProfileIndex = serde_json::from_value(serde_json::json!({"profiles":[{
            "id":"p1", "name":"Test", "format":"links",
            "source":{"kind":"remote", "url":"https://sub.example", "backup_urls":["https://mirror.example"],
                      "headers":[{"name":"X-Token", "value":"private"}]}
        }]})).unwrap();
        std::fs::write(paths.profiles_index(), "previous").unwrap();
        for failing in ["https://sub.example", "https://mirror.example", "private"] {
            let result = idx.save_with(&paths, &ProfileIndex::default(), |text| {
                if text == failing { Err(std::io::Error::other("sealing failed")) } else { Ok("sealed".into()) }
            });
            assert!(result.is_err());
            assert_eq!(std::fs::read_to_string(paths.profiles_index()).unwrap(), "previous");
        }
    }

    #[test]
    fn old_sources_need_no_backup_addresses_and_unreadable_ones_are_skipped() {
        let old: Source = serde_json::from_str(r#"{"kind":"remote","url":"https://sub.example"}"#).unwrap();
        assert!(matches!(&old, Source::Remote { backup_urls, .. } if backup_urls.is_empty()));
        assert!(!serde_json::to_string(&old).unwrap().contains("backup_urls"));

        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path()).unwrap();
        let index = serde_json::json!({"profiles":[{
            "id":"p1", "name":"Test", "format":"links",
            "source":{"kind":"remote", "url":"https://sub.example",
                      "backup_urls":["kova-sealed:v1:!hidden", "https://mirror.example"],
                      "headers":[{"name":"X-Token", "value":"kova-sealed:v1:!token"}]}
        }]});
        write_json(&paths.profiles_index(), &index).unwrap();
        let mut idx = ProfileIndex::load(&paths);
        let p = &mut idx.profiles[0];
        assert_eq!(p.warnings, ["A backup address could not be decrypted. Add it again"]);
        let Source::Remote { url, backup_urls, .. } = &mut p.source else { unreachable!() };
        assert_eq!(backup_urls.as_slice(), ["https://mirror.example"]);
        *url = "https://other.example".into();
        idx.save(&paths).unwrap();
        let saved = std::fs::read_to_string(paths.profiles_index()).unwrap();
        assert!(!saved.contains("!hidden") && !saved.contains("!token"));
        assert!(ProfileIndex::load(&paths).profiles[0].warnings.is_empty());
    }

    #[test]
    fn unknown_theme_loads_as_dark() {
        assert_eq!(serde_json::from_str::<Theme>("\"nord\"").unwrap(), Theme::Nord);
        assert_eq!(serde_json::from_str::<Theme>("\"dark\"").unwrap(), Theme::Dark);
        assert_eq!(serde_json::from_str::<Theme>("\"aurora\"").unwrap(), Theme::Dark);
    }
}

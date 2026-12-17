//! Installing and updating the Mihomo and Xray binaries from their GitHub releases.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

use kova_core::CoreKind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::{Error, fetch};

pub fn binary_name(core: CoreKind) -> &'static str {
    match (core, cfg!(windows)) {
        (CoreKind::Mihomo, true) => "mihomo.exe",
        (CoreKind::Mihomo, false) => "mihomo",
        (CoreKind::Xray, true) => "xray.exe",
        (CoreKind::Xray, false) => "xray",
        (CoreKind::Shoes, true) => "shoes.exe",
        (CoreKind::Shoes, false) => "shoes",
    }
}

pub fn binary_path(cores_dir: &Path, core: CoreKind) -> PathBuf {
    #[cfg(target_os = "android")]
    if let Some(dir) = android::bundled_dir() {
        return dir.join(android::lib_name(core));
    }
    cores_dir.join(binary_name(core))
}

/// Android runs only programs that ship inside the app, so there the cores come as
/// native libraries in the app's library folder, next to Kova's own, and are updated
/// with the app.
#[cfg(target_os = "android")]
mod android {
    use std::path::{Path, PathBuf};
    use std::sync::OnceLock;

    use kova_core::CoreKind;

    pub fn lib_name(core: CoreKind) -> &'static str {
        match core {
            CoreKind::Mihomo => "libmihomo.so",
            CoreKind::Xray => "libxray.so",
            CoreKind::Shoes => "libshoes.so",
        }
    }

    /// The folder Android unpacked the app's libraries to, found from where Kova's own
    /// library is loaded.
    pub fn bundled_dir() -> Option<&'static Path> {
        static DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
        DIR.get_or_init(|| {
            let maps = std::fs::read_to_string("/proc/self/maps").ok()?;
            let lib = maps.lines().filter_map(|l| l.split_whitespace().nth(5)).find(|p| p.ends_with("/libkova_app.so"))?;
            Path::new(lib).parent().map(Path::to_path_buf)
        })
        .as_deref()
    }
}

/// Whether `core` exists for this system. Shoes publishes Linux and macOS builds only,
/// and isn't built into the Android app.
pub fn available(core: CoreKind) -> bool {
    core != CoreKind::Shoes || cfg!(any(target_os = "linux", target_os = "macos"))
}

fn repo(core: CoreKind) -> &'static str {
    match core {
        CoreKind::Mihomo => "MetaCubeX/mihomo",
        CoreKind::Xray => "XTLS/Xray-core",
        CoreKind::Shoes => "cfal/shoes",
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreStatus {
    pub core: CoreKind,
    pub installed: Option<String>,
    pub latest: Option<String>,
}

impl CoreStatus {
    pub fn update_available(&self) -> bool {
        match (&self.installed, &self.latest) {
            (Some(i), Some(l)) => normalise(i) != normalise(l),
            (None, Some(_)) => true,
            _ => false,
        }
    }
}

fn normalise(v: &str) -> &str {
    v.trim_start_matches('v')
}

/// Version reported by the installed binary, e.g. `v1.19.15` or `25.10.15`.
pub fn installed_version(cores_dir: &Path, core: CoreKind) -> Option<String> {
    let bin = binary_path(cores_dir, core);
    if !bin.exists() {
        return None;
    }
    let arg = match core {
        CoreKind::Mihomo => "-v",
        CoreKind::Xray => "version",
        CoreKind::Shoes => "--version",
    };
    let mut cmd = Command::new(bin);
    cmd.arg(arg);
    crate::process::hide_window(&mut cmd);
    let out = cmd.output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next()?;
    // "Mihomo Meta v1.19.15 windows amd64 with go1.25 ..." / "Xray 25.10.15 (Xray, Penetrates Everything.) ..."
    first.split_whitespace().find(|w| w.trim_start_matches('v').chars().next().is_some_and(|c| c.is_ascii_digit()) && w.contains('.')).map(String::from)
}

#[derive(Debug, Deserialize)]
struct Release {
    tag_name: String,
    assets: Vec<Asset>,
}

#[derive(Debug, Deserialize)]
struct Asset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    digest: Option<String>,
}

/// The versions Kova's builds ship, for every system: reviewed and changed only by
/// editing this file (`scripts/android-cores.json`, named for where it began). The
/// installers carry these, and the tests run against them. Beside each tag it holds the
/// SHA-256 of every file of that release Kova may download (`scripts/pin-cores.mjs`
/// writes them).
const PINNED: &str = include_str!("../../../scripts/android-cores.json");

/// What [`PINNED`] says about `core`.
fn pin(core: CoreKind) -> serde_json::Value {
    let pins: serde_json::Value = serde_json::from_str(PINNED).expect("android-cores.json is valid JSON");
    let key = match core {
        CoreKind::Mihomo => "mihomo",
        CoreKind::Xray => "xray",
        CoreKind::Shoes => "shoes",
    };
    pins[key].clone()
}

/// The release tag of `core` that Kova's builds ship (see [`PINNED`]).
pub fn pinned_tag(core: CoreKind) -> String {
    pin(core)["tag"].as_str().expect("a pinned tag for each core").to_string()
}

/// The SHA-256 the file `asset` of `core`'s pinned release had when the pin was
/// reviewed. GitHub's own digest only says a download is the file the release holds
/// now; this says the release still holds the file that was reviewed.
fn pinned_sha256(core: CoreKind, asset: &str) -> Option<String> {
    pin(core)["sha256"][asset].as_str().map(str::to_ascii_lowercase)
}

async fn latest_release(core: CoreKind) -> Result<Release, Error> {
    release(core, None, None).await
}

/// A release of `core`: the one tagged `tag`, or the latest. Asked through `proxy` when given.
async fn release(core: CoreKind, tag: Option<&str>, proxy: Option<&str>) -> Result<Release, Error> {
    let c = fetch::client(proxy, fetch::APP_UA)?;
    let url = match tag {
        Some(t) => format!("https://api.github.com/repos/{}/releases/tags/{t}", repo(core)),
        None => format!("https://api.github.com/repos/{}/releases/latest", repo(core)),
    };
    let mut req = c.get(url).header("Accept", "application/vnd.github+json");
    // Release builds run where many share GitHub's limit for anonymous requests.
    if let Ok(token) = std::env::var("GITHUB_TOKEN") {
        req = req.bearer_auth(token);
    }
    let r = req.send().await?;
    if !r.status().is_success() {
        return Err(Error::Http(format!("GitHub answered {}", r.status())));
    }
    Ok(r.json().await?)
}

pub async fn latest_version(core: CoreKind) -> Result<String, Error> {
    Ok(latest_release(core).await?.tag_name)
}

fn os_arch() -> (&'static str, &'static str) {
    let os = if cfg!(windows) { "windows" } else if cfg!(target_os = "macos") { "darwin" } else { "linux" };
    let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "amd64" };
    (os, arch)
}

/// Pick the release asset for this system and `arch` ("amd64" or "arm64"), most
/// compatible build first.
fn pick_asset<'a>(core: CoreKind, rel: &'a Release, arch: &str) -> Option<&'a Asset> {
    let (os, _) = os_arch();
    let tag = &rel.tag_name;
    let candidates: Vec<String> = match core {
        CoreKind::Mihomo => {
            let ext = if os == "windows" { "zip" } else { "gz" };
            let mut c = Vec::new();
            if arch == "amd64" {
                // The default amd64 build needs AVX2-era CPUs; the compatible one runs anywhere.
                c.push(format!("mihomo-{os}-{arch}-compatible-{tag}.{ext}"));
                c.push(format!("mihomo-{os}-{arch}-v1-{tag}.{ext}"));
            }
            c.push(format!("mihomo-{os}-{arch}-{tag}.{ext}"));
            c
        }
        CoreKind::Xray => {
            let os = if os == "darwin" { "macos" } else { os };
            let a = if arch == "arm64" { "arm64-v8a" } else { "64" };
            vec![format!("Xray-{os}-{a}.zip")]
        }
        // Linux (the static musl build) and macOS only: Shoes publishes no Windows build.
        CoreKind::Shoes => {
            let a = if arch == "arm64" { "aarch64" } else { "x86_64" };
            match os {
                "linux" => vec![format!("shoes-{a}-unknown-linux-musl.tar.gz")],
                "darwin" => vec![format!("shoes-{a}-apple-darwin.tar.gz")],
                _ => Vec::new(),
            }
        }
    };
    candidates.iter().find_map(|c| rel.assets.iter().find(|a| &a.name == c))
}

/// Expected SHA-256 of an asset: GitHub's own digest, or Xray's `.dgst` side file.
async fn expected_sha256(c: &reqwest::Client, rel: &Release, asset: &Asset) -> Result<Option<String>, Error> {
    if let Some(d) = asset.digest.as_deref().and_then(|d| d.strip_prefix("sha256:")) {
        return Ok(Some(d.to_ascii_lowercase()));
    }
    let side = format!("{}.dgst", asset.name);
    if let Some(dg) = rel.assets.iter().find(|a| a.name == side) {
        let text = c.get(&dg.browser_download_url).send().await?.text().await?;
        // Lines look like "SHA2-256= <hex>".
        let hex = text.lines().find(|l| l.starts_with("SHA2-256") || l.starts_with("SHA256")).and_then(|l| l.split('=').nth(1)).map(|h| h.trim().to_ascii_lowercase());
        return Ok(hex);
    }
    Ok(None)
}

/// Download, verify and install the latest release. Returns the installed tag.
pub async fn install_latest(cores_dir: &Path, core: CoreKind) -> Result<String, Error> {
    install_latest_for(cores_dir, core, os_arch().1).await
}

/// [`install_latest`] that may fall back to Kova's own running proxy (`proxy`, a URL)
/// when GitHub cannot be reached directly.
pub async fn install_latest_via(cores_dir: &Path, core: CoreKind, proxy: Option<&str>) -> Result<String, Error> {
    install_latest_via_with(cores_dir, core, proxy, fetch::BigLimits::DEFAULT).await
}

/// [`install_latest_via`] with its own download time limits.
pub async fn install_latest_via_with(cores_dir: &Path, core: CoreKind, proxy: Option<&str>, limits: fetch::BigLimits) -> Result<String, Error> {
    install_release(cores_dir, core, None, os_arch().1, proxy, limits).await
}

/// [`install_latest`] for another processor of this system (`"amd64"` or `"arm64"`):
/// building the Intel Mac installer on an Apple-silicon machine.
pub async fn install_latest_for(cores_dir: &Path, core: CoreKind, arch: &str) -> Result<String, Error> {
    install_release(cores_dir, core, None, arch, None, fetch::BigLimits::DEFAULT).await
}

/// Download, verify and install the version Kova's builds ship ([`pinned_tag`]), for
/// `arch`: what the installers carry. Returns the installed tag.
pub async fn install_pinned_for(cores_dir: &Path, core: CoreKind, arch: &str) -> Result<String, Error> {
    install_release(cores_dir, core, Some(&pinned_tag(core)), arch, None, fetch::BigLimits::DEFAULT).await
}

/// [`install_pinned_for`] for this system's processor.
pub async fn install_pinned(cores_dir: &Path, core: CoreKind) -> Result<String, Error> {
    install_pinned_for(cores_dir, core, os_arch().1).await
}

/// [`install_pinned`] with its own download time limits, for callers that are waited on
/// (the Windows service; see [`fetch::BigLimits::QUICK`]).
pub async fn install_pinned_with(cores_dir: &Path, core: CoreKind, limits: fetch::BigLimits) -> Result<String, Error> {
    install_release(cores_dir, core, Some(&pinned_tag(core)), os_arch().1, None, limits).await
}

/// [`install_pinned`] that may fall back to Kova's own running proxy, see [`install_latest_via`].
pub async fn install_pinned_via(cores_dir: &Path, core: CoreKind, proxy: Option<&str>) -> Result<String, Error> {
    install_pinned_via_with(cores_dir, core, proxy, fetch::BigLimits::DEFAULT).await
}

/// [`install_pinned_via`] with its own download time limits.
pub async fn install_pinned_via_with(cores_dir: &Path, core: CoreKind, proxy: Option<&str>, limits: fetch::BigLimits) -> Result<String, Error> {
    install_release(cores_dir, core, Some(&pinned_tag(core)), os_arch().1, proxy, limits).await
}

/// What one download pass brings: the release's tag, the chosen file, the checksum it
/// should have and its bytes.
struct Fetched {
    tag: String,
    asset_name: String,
    expected: String,
    data: Vec<u8>,
}

/// Everything that talks to the network when installing a core, as one pass that goes
/// through `proxy` or directly, so a retry through Kova's proxy repeats all of it (GitHub's
/// API may be blocked just like the file host). The file itself has no total time limit,
/// only the idle one of `limits` and a ceiling of minutes (see [`fetch::BigLimits`]); a
/// direct pass that has the proxy to fall back on (`has_fallback`) gets a shorter ceiling.
async fn fetch_asset(core: CoreKind, tag: Option<&str>, arch: &str, proxy: Option<&str>, limits: fetch::BigLimits, has_fallback: bool) -> Result<Fetched, Error> {
    let rel = release(core, tag, proxy).await?;
    let asset = pick_asset(core, &rel, arch).ok_or_else(|| Error::Core(format!("no {} build for this system in {}", core.label(), rel.tag_name)))?;
    let c = fetch::client(proxy, fetch::APP_UA)?;
    let expected = expected_sha256(&c, &rel, asset).await?.ok_or_else(|| Error::Core(format!("{} has no published checksum; refusing to install it", asset.name)))?;
    let data = fetch::download_big(&asset.browser_download_url, proxy, limits.for_attempt(proxy.is_none(), has_fallback)).await?;
    Ok(Fetched { tag: rel.tag_name.clone(), asset_name: asset.name.clone(), expected, data })
}

async fn install_release(cores_dir: &Path, core: CoreKind, tag: Option<&str>, arch: &str, proxy: Option<&str>, limits: fetch::BigLimits) -> Result<String, Error> {
    if cfg!(target_os = "android") {
        return Err(Error::Core(format!("On Android, {} is updated together with Kova", core.label())));
    }
    if core == CoreKind::Shoes && !available(core) {
        return Err(Error::Core("Shoes has no Windows build yet; it runs on Linux and macOS".into()));
    }
    let what = core.label().to_string();
    let has_fallback = proxy.is_some();
    let Fetched { tag: rel_tag, asset_name, expected, data } = fetch::with_proxy_fallback(proxy, &what, |p| {
        let tag = tag.map(str::to_string);
        let arch = arch.to_string();
        async move { fetch_asset(core, tag.as_deref(), &arch, p.as_deref(), limits, has_fallback).await }
    })
    .await?;
    let actual = hex::encode(Sha256::digest(&data));
    if actual != expected {
        return Err(Error::Core(format!("checksum mismatch for {asset_name}: expected {expected}, got {actual}")));
    }
    if tag.is_some() {
        let pinned = pinned_sha256(core, &asset_name).ok_or_else(|| Error::Core(format!("{asset_name} has no pinned checksum; refusing to install it")))?;
        if actual != pinned {
            return Err(Error::Core(format!("{asset_name} is not the file Kova pinned: expected {pinned}, got {actual}")));
        }
    }

    let staging = cores_dir.join(format!(".staging-{}", core.label().to_lowercase()));
    let _ = std::fs::remove_dir_all(&staging);
    std::fs::create_dir_all(&staging)?;
    let bin_name = binary_name(core);
    let staged_bin = staging.join(bin_name);
    let staging2 = staging.clone();
    let asset_name2 = asset_name.clone();
    let keep_geodata = crate::geodata::marker(cores_dir).is_some();
    tokio::task::spawn_blocking(move || extract(&asset_name2, &data, core, &staging2, keep_geodata)).await.expect("extract task")?;
    if !staged_bin.exists() {
        return Err(Error::Core(format!("{asset_name} did not contain {bin_name}")));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&staged_bin, std::fs::Permissions::from_mode(0o755))?;
    }
    for entry in std::fs::read_dir(&staging)? {
        let entry = entry?;
        let dest = cores_dir.join(entry.file_name());
        // On Windows a running binary can't be replaced but can be renamed out of the way.
        if dest.exists() {
            let old = dest.with_extension("old");
            let _ = std::fs::remove_file(&old);
            std::fs::rename(&dest, &old)?;
        }
        std::fs::rename(entry.path(), &dest)?;
    }
    let _ = std::fs::remove_dir_all(&staging);
    Ok(rel_tag)
}

/// Copy the cores and routing data that came with the installer into `cores_dir`, for
/// whatever isn't there yet: Kova then works on its first start even where GitHub, which
/// it would download them from, is blocked. Later updates still come from GitHub.
pub fn adopt_bundled(bundle_dir: &Path, cores_dir: &Path) -> Vec<String> {
    let mut adopted = Vec::new();
    let Ok(entries) = std::fs::read_dir(bundle_dir) else { return adopted };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let dest = cores_dir.join(&name);
        if !entry.path().is_file() || dest.exists() {
            continue;
        }
        // A locked marker must never vouch for a mixed pair. Leave the gap
        // for the original source and continue installing the executables.
        if crate::geodata::FILES.iter().any(|f| name.eq_ignore_ascii_case(f))
            && crate::geodata::invalidate_marker(cores_dir).is_err()
        {
            continue;
        }
        if std::fs::create_dir_all(cores_dir).is_err() || std::fs::copy(entry.path(), &dest).is_err() {
            continue;
        }
        #[cfg(unix)]
        if !name.ends_with(".dat") {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o755));
        }
        adopted.push(name);
    }
    adopted
}

/// Most bytes read from one unpacked file, so a decompression bomb cannot exhaust memory.
const MAX_UNPACKED: u64 = 512 * 1024 * 1024;

/// Reads `r` to the end, failing if it holds more than `limit` bytes.
fn read_limited(r: impl Read, limit: u64) -> Result<Vec<u8>, Error> {
    let mut buf = Vec::new();
    r.take(limit + 1).read_to_end(&mut buf)?;
    if buf.len() as u64 > limit {
        return Err(Error::Core("an unpacked file is larger than the allowed size".into()));
    }
    Ok(buf)
}

/// Unpacks the downloaded core archive into `out`. The archive is a .tar.gz
/// (Shoes), a bare .gz, or a .zip. Only the core binary is kept, plus the
/// `.dat` geodata files from zip archives unless `keep_geodata` is true.
/// Entries are matched by file name only, so paths inside the archive are
/// never used to write outside `out`. Each unpacked file is limited to 512 MiB.
fn extract(name: &str, data: &[u8], core: CoreKind, out: &Path, keep_geodata: bool) -> Result<(), Error> {
    let bin = binary_name(core);
    // Shoes: one program in a tar.gz.
    if name.ends_with(".tar.gz") {
        let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(data));
        for entry in archive.entries()? {
            let mut entry = entry?;
            let file = entry.path()?.file_name().map(|n| n.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
            if file == bin {
                let buf = read_limited(&mut entry, MAX_UNPACKED)?;
                std::fs::write(out.join(bin), buf)?;
                return Ok(());
            }
        }
        return Err(Error::Core(format!("{name} did not contain {bin}")));
    }
    if name.ends_with(".gz") {
        let d = flate2::read::GzDecoder::new(data);
        let buf = read_limited(d, MAX_UNPACKED)?;
        std::fs::write(out.join(bin), buf)?;
        return Ok(());
    }
    let mut z = zip::ZipArchive::new(std::io::Cursor::new(data)).map_err(|e| Error::Core(format!("bad archive: {e}")))?;
    for i in 0..z.len() {
        let mut f = z.by_index(i).map_err(|e| Error::Core(format!("bad archive: {e}")))?;
        if f.is_dir() {
            continue;
        }
        let entry_name = f.name().map(|n| n.to_string()).unwrap_or_default();
        let file = Path::new(&entry_name).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        let lower = file.to_ascii_lowercase();
        // Mihomo's archive holds e.g. `mihomo-windows-amd64-compatible.exe`; Xray's holds `xray.exe`.
        let is_core = match core {
            CoreKind::Mihomo => lower.starts_with("mihomo") && (lower.ends_with(".exe") || !lower.contains('.')),
            CoreKind::Xray => lower == "xray.exe" || lower == "xray",
            CoreKind::Shoes => lower == "shoes.exe" || lower == "shoes",
        };
        let target = if is_core {
            bin.to_string()
        } else if lower.ends_with(".dat") && !keep_geodata {
            // Xray ships default geodata; don't overwrite files from a source the user chose.
            file
        } else {
            continue;
        };
        let buf = read_limited(&mut f, MAX_UNPACKED)?;
        std::fs::write(out.join(target), buf)?;
    }
    Ok(())
}

pub async fn status(cores_dir: &Path, core: CoreKind, check_latest: bool) -> CoreStatus {
    let dir = cores_dir.to_path_buf();
    let installed = tokio::task::spawn_blocking(move || installed_version(&dir, core)).await.ok().flatten();
    // On Android the cores can't be replaced separately, so there is nothing to offer.
    let latest = if check_latest && !cfg!(target_os = "android") { latest_version(core).await.ok() } else { None };
    CoreStatus { core, installed, latest }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file exactly at the limit is read; one byte over is refused.
    #[test]
    fn read_limited_enforces_the_cap() {
        let data = vec![7u8; 100];
        assert_eq!(read_limited(std::io::Cursor::new(&data), 100).unwrap().len(), 100);
        assert!(read_limited(std::io::Cursor::new(&data), 99).is_err());
    }

    /// Every pinned core names the checksum of each file it may be installed from.
    #[test]
    fn pinned_cores_have_checksums() {
        for (core, some_file) in [(CoreKind::Mihomo, "mihomo-linux-arm64"), (CoreKind::Xray, "Xray-linux-64.zip"), (CoreKind::Shoes, "shoes-x86_64-unknown-linux-musl.tar.gz")] {
            let pin = pin(core);
            let files = pin["sha256"].as_object().unwrap_or_else(|| panic!("{}: run scripts/pin-cores.mjs", core.label()));
            let name = files.keys().find(|n| n.starts_with(some_file)).unwrap_or_else(|| panic!("{}: no {some_file}", core.label()));
            let sum = pinned_sha256(core, name).unwrap();
            assert!(sum.len() == 64 && sum.bytes().all(|b| b.is_ascii_hexdigit()), "{name}: {sum}");
            // Mihomo's files carry the version in their name: checksums left from another
            // version would be for files this one doesn't have.
            if core == CoreKind::Mihomo {
                assert!(files.keys().all(|n| n.contains(&pinned_tag(core))), "{:?}", files.keys().collect::<Vec<_>>());
            }
            assert_eq!(pinned_sha256(core, "something-else.zip"), None);
        }
    }
}

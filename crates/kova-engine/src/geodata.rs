//! Downloading and installing GeoIP / GeoSite databases.
//!
//! The files live in the cores folder (Xray reads them from there through
//! `XRAY_LOCATION_ASSET`) and are linked into each Mihomo home as `GeoIP.dat` /
//! `GeoSite.dat`, so the ~100 MB Russian lists exist once no matter how many homes use
//! them: hard links where the system allows them, symbolic links on Android, which
//! allows apps none. `geodata.json` beside them records where they came from.
//!
//! Every source also keeps its own copy in `geodata-cache/<id>/`, so switching back to a
//! source downloaded recently is a local link, not another 100 MB download. A copy that
//! is neither in use nor current any more is removed.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use kova_core::options::GeoSource;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::store::{now, write_atomic};
use crate::{Error, fetch};

pub const FILES: [&str; 2] = ["geoip.dat", "geosite.dat"];
const MARKER: &str = "geodata.json";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Marker {
    pub source: String,
    /// Checked against the publisher's SHA-256 digest.
    pub verified: bool,
    pub updated_at: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
    pub categories: usize,
}

#[derive(Debug, Clone, Serialize)]
pub struct GeoInfo {
    /// What the installed files came from; `None` when they shipped with Xray.
    pub installed: Option<Marker>,
    pub files: Vec<FileInfo>,
    /// Categories the enabled presets need but the files don't have, e.g. `geosite:ru-blocked`.
    pub missing: Vec<String>,
    /// The last update of the chosen source's data failed (the engine knows; see
    /// `Engine::geodata_info`).
    pub update_failed: bool,
}

/// What "Update now" did: the marker of the data it left installed, and whether anything
/// changed.
#[derive(Debug, Clone, Serialize)]
pub struct Updated {
    #[serde(flatten)]
    pub marker: Marker,
    /// The installed data is other than before, or the connection was reloaded to take
    /// it up.
    pub changed: bool,
}

pub fn marker(cores_dir: &Path) -> Option<Marker> {
    std::fs::read(cores_dir.join(MARKER)).ok().and_then(|b| serde_json::from_slice(&b).ok())
}

/// A file's size and modification time. Copies that match in both count as one file (see
/// `share_cached_copies`).
type Stamp = (u64, Option<std::time::SystemTime>);

fn stamp(path: &Path) -> Option<Stamp> {
    std::fs::metadata(path).ok().map(|m| (m.len(), m.modified().ok()))
}

/// The stamps of the installed files, to tell the data a connection was started with from
/// what is installed later. The default, no stamps, stands for no routing data. An update
/// leaves the stamp of a file whose bytes stay the same (see `cache_file`).
pub(crate) type Installed = [Option<Stamp>; 2];

pub(crate) fn installed(cores_dir: &Path) -> Installed {
    FILES.map(|f| stamp(&cores_dir.join(f)))
}

/// Category names of an installed file, or `None` if it is absent or unreadable.
/// Parsing the Russian lists means reading ~90 MB, so results are kept until the file
/// changes (by size or modification time).
fn categories_of(path: &Path) -> Option<std::sync::Arc<Vec<String>>> {
    use std::sync::{Arc, Mutex, OnceLock};
    type Key = (u64, Option<std::time::SystemTime>);
    type Cache = Mutex<HashMap<std::path::PathBuf, (Key, Arc<Vec<String>>)>>;
    static CACHE: OnceLock<Cache> = OnceLock::new();
    let meta = std::fs::metadata(path).ok()?;
    let key = (meta.len(), meta.modified().ok());
    let cache = CACHE.get_or_init(Default::default);
    if let Some((k, cats)) = cache.lock().unwrap().get(path)
        && *k == key {
            return Some(cats.clone());
        }
    let data = std::fs::read(path).ok()?;
    let cats = Arc::new(kova_core::geodata::categories(&data).ok()?);
    cache.lock().unwrap().insert(path.to_path_buf(), (key, cats.clone()));
    Some(cats)
}

/// Describe the installed files and check them against the categories presets need.
pub fn info(cores_dir: &Path, needed_site: &[&str], needed_ip: &[&str]) -> GeoInfo {
    let mut files = Vec::new();
    let mut missing = Vec::new();
    for (name, needed, prefix) in [("geoip.dat", needed_ip, "geoip"), ("geosite.dat", needed_site, "geosite")] {
        let path = cores_dir.join(name);
        let Some(cats) = categories_of(&path) else { continue };
        let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        for n in needed {
            if !cats.iter().any(|c| c == n) {
                missing.push(format!("{prefix}:{n}"));
            }
        }
        files.push(FileInfo { name: name.to_string(), size, categories: cats.len() });
    }
    GeoInfo { installed: marker(cores_dir), files, missing, update_failed: false }
}

/// Of the categories in `site` and `ip`, those the files in `dir` don't have although
/// they are in `added` (what a settings change newly names) or the installed files have
/// them: what putting `dir`'s files in use would break. Written like [`GeoInfo::missing`].
/// A file that is absent says nothing.
pub fn lacking(dir: &Path, cores_dir: &Path, site: &[&str], ip: &[&str], added: &[String]) -> Vec<String> {
    let installed = info(cores_dir, site, ip);
    let installed_has = |m: &String| {
        let file = if m.starts_with("geosite:") { "geosite.dat" } else { "geoip.dat" };
        installed.files.iter().any(|f| f.name == file) && !installed.missing.contains(m)
    };
    info(dir, site, ip).missing.into_iter().filter(|m| added.contains(m) || installed_has(m)).collect()
}

/// How long a downloaded copy counts as current.
pub fn max_age(source: &GeoSource) -> i64 {
    max_age_of(&source.id())
}

/// [`max_age`] for a source by the name its marker records.
fn max_age_of(id: &str) -> i64 {
    if id == GeoSource::Runetfreedom.id() { 12 * 3600 } else { 7 * 86400 }
}

pub(crate) fn cache_dir(cores_dir: &Path, source: &GeoSource) -> std::path::PathBuf {
    let id = hex::encode(&Sha256::digest(source.id().as_bytes())[..6]);
    cores_dir.join("geodata-cache").join(id)
}

fn is_fresh(dir: &Path, source: &GeoSource) -> Option<Marker> {
    let m = marker(dir)?;
    let complete = FILES.iter().all(|f| dir.join(f).exists());
    (complete && m.source == source.id() && now() - m.updated_at < max_age(source)).then_some(m)
}

/// Put `from`'s bytes at `to`, keeping the modification time, so later "is it the same
/// file" checks work. A hard link where the system allows one, so the linked places
/// share one copy of the file. Android allows apps none, so there (and wherever else a
/// hard link fails) `to` becomes a symbolic link to `from`, which shares the copy just
/// as well. A plain copy is the last resort.
fn place(from: &Path, to: &Path) -> std::io::Result<()> {
    place_as(from, to, true)
}

/// [`place`], with hard links tried only when `hard_links` is set (tests turn them off
/// to take the path Android takes).
fn place_as(from: &Path, to: &Path, hard_links: bool) -> std::io::Result<()> {
    std::fs::metadata(from)?;
    // Already one file: nothing to do. And when `from` is itself a link to `to`, a
    // link back would leave two names pointing at each other and no file.
    if same_file(from, to) {
        return Ok(());
    }
    let tmp = crate::store::temp_path(to);
    let hard = if hard_links { std::fs::hard_link(from, &tmp) } else { Err(std::io::Error::other("hard links are off")) };
    if let Err(err) = hard
        && let Err(soft) = symlink(from, &tmp)
    {
        tracing::warn!("{}: could not link it ({err}; {soft}); copying it instead", to.display());
        std::fs::copy(from, &tmp)?;
        if let Ok(t) = std::fs::metadata(from).and_then(|m| m.modified()) {
            let _ = std::fs::File::options().write(true).open(&tmp).and_then(|f| f.set_modified(t));
        }
    }
    std::fs::rename(&tmp, to).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })
}

/// A symbolic link at `at` to `from`, by its full path so it holds wherever it is read from.
#[cfg(unix)]
fn symlink(from: &Path, at: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(std::path::absolute(from)?, at)
}

/// Windows lets ordinary accounts make hard links but not symbolic ones.
#[cfg(not(unix))]
fn symlink(_from: &Path, _at: &Path) -> std::io::Result<()> {
    Err(std::io::Error::other("no symbolic links here"))
}

/// Whether both paths are the same file on disk (linked either way), where that can be told.
fn same_file(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => (a.dev(), a.ino()) == (b.dev(), b.ino()),
            _ => false,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        false
    }
}

/// Copies of the active files that earlier versions left in the download cache are
/// the same bytes: link them to the active files so each list is on disk once.
pub fn share_cached_copies(cores_dir: &Path) {
    let Ok(caches) = std::fs::read_dir(cores_dir.join("geodata-cache")) else { return };
    for cache in caches.flatten() {
        for f in FILES {
            let (active, copy) = (cores_dir.join(f), cache.path().join(f));
            if stamp(&active).is_some() && stamp(&active) == stamp(&copy) && !same_file(&active, &copy) {
                let _ = place(&active, &copy);
            }
        }
    }
}

/// Remove the downloaded copies of sources that are neither in use nor current. Such a
/// copy is never read again: switching back to its source downloads a new one. On a
/// phone the Russian lists alone are 100 MB.
pub fn drop_stale_caches(cores_dir: &Path) {
    let Ok(caches) = std::fs::read_dir(cores_dir.join("geodata-cache")) else { return };
    let active = marker(cores_dir).map(|m| m.source);
    for cache in caches.flatten() {
        let dir = cache.path();
        // A copy without its marker may be a download still being written.
        let Some(m) = marker(&dir) else { continue };
        let in_use = Some(&m.source) == active.as_ref() || FILES.iter().any(|f| same_file(&cores_dir.join(f), &dir.join(f)));
        if !in_use && now() - m.updated_at >= max_age_of(&m.source) {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => tracing::info!("removed the old routing data of {}", m.source),
                Err(e) => tracing::warn!("could not remove the old routing data of {}: {e}", m.source),
            }
        }
    }
}

/// The big files under `root`, with how many names each has, and how much disk they
/// use once a file with several names is counted once; one line each, for the log.
pub fn usage_report(root: &Path) -> Vec<String> {
    fn walk(dir: &Path, out: &mut Vec<(std::path::PathBuf, std::fs::Metadata)>) {
        for e in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let Ok(m) = e.metadata() else { continue };
            if m.is_dir() {
                walk(&e.path(), out);
            } else if m.len() >= 5 << 20 {
                out.push((e.path(), m));
            }
        }
    }
    let mut files = Vec::new();
    walk(root, &mut files);
    let mut seen = std::collections::HashSet::new();
    let (mut total, mut once) = (0u64, 0u64);
    let mut lines = Vec::new();
    for (path, m) in &files {
        #[cfg(unix)]
        let (names, id) = {
            use std::os::unix::fs::MetadataExt;
            (m.nlink(), Some((m.dev(), m.ino())))
        };
        #[cfg(not(unix))]
        let (names, id) = (1, None::<(u64, u64)>);
        total += m.len();
        if id.is_none_or(|id| seen.insert(id)) {
            once += m.len();
        }
        let shown = path.strip_prefix(root).unwrap_or(path);
        lines.push(format!("storage: {} {} MB, {names} name(s)", shown.display(), m.len() >> 20));
    }
    lines.push(format!("storage: big files {} MB by name, {} MB on disk", total >> 20, once >> 20));
    lines
}

/// Make the copy in `from` the active one.
fn install(from: &Path, cores_dir: &Path) -> Result<Marker, Error> {
    for f in FILES.iter().chain(std::iter::once(&MARKER)) {
        place(&from.join(f), &cores_dir.join(f))?;
    }
    marker(cores_dir).ok_or_else(|| Error::Other("the routing data could not be installed".into()))
}

/// Fetch `source` again (with published digests, only what changed), verify it and make
/// it active.
pub async fn update(cores_dir: &Path, source: &GeoSource, proxy: Option<&str>) -> Result<Marker, Error> {
    download_into(cores_dir, source, proxy).await?;
    install(&cache_dir(cores_dir, source), cores_dir)
}

/// Make `source` active, downloading only if there is no current copy of it. Returns
/// the marker and whether a download happened.
pub async fn switch_to(cores_dir: &Path, source: &GeoSource, proxy: Option<&str>) -> Result<(Marker, bool), Error> {
    if let Some(m) = is_fresh(cores_dir, source) {
        return Ok((m, false));
    }
    let cache = cache_dir(cores_dir, source);
    if is_fresh(&cache, source).is_some() {
        return Ok((install(&cache, cores_dir)?, false));
    }
    Ok((update(cores_dir, source, proxy).await?, true))
}

/// A current copy of `source`, to look at before it is made active: the installed one,
/// the cached one, or one downloaded now into the cache. Returns its folder.
pub async fn fetch_copy(cores_dir: &Path, source: &GeoSource, proxy: Option<&str>) -> Result<std::path::PathBuf, Error> {
    if is_fresh(cores_dir, source).is_some() {
        return Ok(cores_dir.to_path_buf());
    }
    let cache = cache_dir(cores_dir, source);
    if is_fresh(&cache, source).is_none() {
        download_into(cores_dir, source, proxy).await?;
    }
    Ok(cache)
}

/// The first half of [`update`]: download `source` into its cache and verify it, without
/// touching the active copy. [`install_downloaded`] makes it active.
pub async fn download(cores_dir: &Path, source: &GeoSource, proxy: Option<&str>) -> Result<Marker, Error> {
    download_into(cores_dir, source, proxy).await
}

/// The second half of [`update`]: make the copy [`download`] fetched the active one.
pub fn install_downloaded(cores_dir: &Path, source: &GeoSource) -> Result<Marker, Error> {
    install(&cache_dir(cores_dir, source), cores_dir)
}

/// Make sure `source`'s data is installed, downloading only when it is missing or came
/// from another source. Unlike [`switch_to`] an old copy is kept: used when a download
/// would hold up connecting, while regular refreshes happen elsewhere.
pub async fn ensure(cores_dir: &Path, source: &GeoSource, proxy: Option<&str>) -> Result<(Marker, bool), Error> {
    if let Some(m) = marker(cores_dir)
        && m.source == source.id() && FILES.iter().all(|f| cores_dir.join(f).exists()) {
            return Ok((m, false));
        }
    switch_to(cores_dir, source, proxy).await
}

/// How long a download may go without receiving a single byte before it is given up.
const READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// Client for the big files (the Russian lists are ~70 MB): no overall timeout, only a
/// connect timeout and one for silence, so a server that stalls mid-file can't hang the
/// download (and the geodata lock with it).
fn big_client(proxy: Option<&str>, read_timeout: std::time::Duration) -> Result<reqwest::Client, Error> {
    let big = fetch::builder().user_agent(fetch::APP_UA).connect_timeout(std::time::Duration::from_secs(15)).read_timeout(read_timeout);
    let big = match proxy {
        Some(p) => big.proxy(reqwest::Proxy::all(p)?),
        None => big.no_proxy(),
    };
    Ok(big.build()?)
}

/// What a download that breaks off, or an answer that can't be read, is reported as.
const DAMAGED: &str = "the routing data download broke off or arrived damaged. Try again";

/// A failed request for the routing data. [`Error::Net`] words an unreadable answer for
/// subscriptions, so that one is worded here.
fn request_failed(e: reqwest::Error) -> Error {
    if !e.is_decode() || e.is_timeout() {
        return e.into();
    }
    tracing::warn!("routing data: {}", fetch::describe(&e.without_url()));
    Error::Other(DAMAGED.into())
}

/// A file that was read, with the stamp it had.
struct Seen {
    path: PathBuf,
    at: Stamp,
}

impl Seen {
    /// Whether `path` passes for that file, unchanged since: it is the same file on disk
    /// where that can be told, and has the same stamp where it can't (Windows).
    fn is_also(&self, path: &Path) -> bool {
        stamp(path) == Some(self.at) && (!cfg!(unix) || same_file(path, &self.path))
    }
}

/// What looking for a file's bytes among the copies held found.
#[derive(Default)]
struct Search {
    /// The bytes, and the file they were read from.
    held: Option<(Vec<u8>, Seen)>,
    /// Files read that hold other bytes.
    other: Vec<Seen>,
}

/// Look in `paths` for a file whose SHA-256 is `digest`. A copy that is absent or damaged
/// doesn't match. The lists are big, so a file is not read when it isn't `size` bytes long
/// (as the release lists it, if it does), or when it is one read already.
fn find_copy(paths: [PathBuf; 2], digest: &str, size: Option<u64>, mut read: impl FnMut(&Path) -> std::io::Result<Vec<u8>>) -> Search {
    let mut other: Vec<Seen> = Vec::new();
    for path in paths {
        let Some(at) = stamp(&path) else { continue };
        if size.is_some_and(|s| s != at.0) || other.iter().any(|o| o.is_also(&path)) {
            continue;
        }
        let Ok(data) = read(&path) else { continue };
        let seen = Seen { path, at };
        if fetch::sha256_hex(&data) == digest {
            return Search { held: Some((data, seen)), other };
        }
        other.push(seen);
    }
    Search { held: None, other }
}

/// [`find_copy`] off the async threads.
async fn held_copy(paths: [PathBuf; 2], digest: String, size: Option<u64>) -> Search {
    tokio::task::spawn_blocking(move || find_copy(paths, &digest, size, |p| std::fs::read(p))).await.expect("routing data hash")
}

/// Put `data`, checked, into the cache as `to`. `from` is the file it was read from, if it
/// was, and `other` are files read that hold other bytes. A cached file stays as it is
/// only when its own bytes are known to be these: they were read from it, or it is read
/// now to see. A file in use (`used`) with the same bytes keeps its identity: `to` gets
/// its modification time, so installing it doesn't pass for new data (see [`Installed`]).
fn cache_file(used: &Path, to: &Path, data: &[u8], from: Option<&Seen>, other: &[Seen]) -> std::io::Result<()> {
    let reads_as = |p: &Path| !other.iter().any(|o| o.is_also(p)) && stamp(p).is_some_and(|s| s.0 == data.len() as u64) && std::fs::read(p).is_ok_and(|d| d == data);
    // A cached file that matches stays the file it is, with the links to it. Not when it
    // is itself a link (earlier versions' copies, see `share_cached_copies`): its bytes
    // would change with whatever it leads to. Looked at only now: the cache may have been
    // removed while the other file downloaded.
    let own = std::fs::symlink_metadata(to).is_ok_and(|m| m.is_file());
    // Having the stamp of the file read is not enough: that says nothing of unread bytes.
    let checked = own && (from.is_some_and(|f| stamp(to) == Some(f.at) && (f.path == to || same_file(to, &f.path))) || reads_as(to));
    // With the same stamp there is no time to take over from the file in use.
    if checked && stamp(to) == stamp(used) {
        return Ok(());
    }
    let theirs = stamp(used).filter(|_| from.is_some_and(|f| f.is_also(used)) || reads_as(used));
    if checked && theirs.is_none() {
        return Ok(());
    }
    write_atomic(to, data)?;
    if let Some((_, Some(t))) = theirs {
        let _ = std::fs::File::options().write(true).open(to).and_then(|f| f.set_modified(t));
    }
    Ok(())
}

/// Check `data` against the digest still to be compared, if any, and that it is routing data.
fn check_file(name: &str, url: &str, data: &[u8], digest: Option<&str>) -> Result<(), Error> {
    if let Some(expected) = digest {
        let actual = fetch::sha256_hex(data);
        if actual != expected {
            return Err(Error::Other(format!("{name} failed its checksum check (expected {expected}, got {actual})")));
        }
    }
    let cats = kova_core::geodata::categories(data).map_err(|e| Error::Other(format!("{name} from {url}: {e}")))?;
    tracing::info!("{name}: {} categories, {} bytes", cats.len(), data.len());
    Ok(())
}

/// Bring `source`'s cache up to date, verifying and validating both files. Nothing is
/// replaced unless both files check out.
async fn download_into(cores_dir: &Path, source: &GeoSource, proxy: Option<&str>) -> Result<Marker, Error> {
    download_from(cores_dir, source, source.release_api(), source.urls(), proxy).await
}

/// [`download_into`] with the addresses given: the release that publishes the digests
/// (`None` for a source without them) and the two files. With digests, a file that Kova
/// already holds, in the cache or installed, is not downloaded again.
async fn download_from(cores_dir: &Path, source: &GeoSource, api: Option<&str>, (geoip_url, geosite_url): (String, String), proxy: Option<&str>) -> Result<Marker, Error> {
    let dir = cache_dir(cores_dir, source);
    let c = fetch::client(proxy, fetch::APP_UA)?;
    // By file name: the SHA-256 and, when listed, the size.
    let digests: HashMap<String, (String, Option<u64>)> = match api {
        Some(api) => {
            let r = c.get(api).header("Accept", "application/vnd.github+json").send().await?.error_for_status()?;
            let v: serde_json::Value = r.json().await.map_err(request_failed)?;
            v["assets"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|a| Some((a["name"].as_str()?.to_string(), (a["digest"].as_str()?.strip_prefix("sha256:")?.to_ascii_lowercase(), a["size"].as_u64()))))
                .collect()
        }
        None => HashMap::new(),
    };
    if geoip_url.is_empty() || geosite_url.is_empty() {
        return Err(Error::Other("Enter both download addresses for the custom routing data".into()));
    }
    if api.is_some()
        && let Some(name) = FILES.iter().find(|f| !digests.contains_key(**f))
    {
        return Err(Error::Other(format!("the release has no checksum for {name}; refusing to install it")));
    }
    let big = big_client(proxy, READ_TIMEOUT)?;
    let mut checked = Vec::new();
    for (name, url) in FILES.into_iter().zip([geoip_url, geosite_url]) {
        let listed = digests.get(name).cloned();
        let search = match &listed {
            Some((d, size)) => held_copy([dir.join(name), cores_dir.join(name)], d.clone(), *size).await,
            None => Search::default(),
        };
        let mut digest = listed.map(|(d, _)| d);
        let (data, from) = match search.held {
            Some((data, from)) => {
                tracing::info!("{name}: unchanged, not downloaded");
                digest = None;
                (data, Some(from))
            }
            None => {
                let body = async { big.get(&url).send().await?.error_for_status()?.bytes().await };
                (Vec::from(body.await.map_err(request_failed)?), None)
            }
        };
        let data = tokio::task::spawn_blocking(move || check_file(name, &url, &data, digest.as_deref()).map(|()| data))
            .await
            .expect("routing data check")?;
        checked.push((name, data, from, search.other));
    }
    std::fs::create_dir_all(&dir)?;
    for (name, data, from, other) in checked {
        cache_file(&cores_dir.join(name), &dir.join(name), &data, from.as_ref(), &other)?;
    }
    let m = Marker { source: source.id(), verified: api.is_some(), updated_at: now() };
    write_atomic(&dir.join(MARKER), &serde_json::to_vec_pretty(&m).expect("json"))?;
    Ok(m)
}

/// Link the installed files into a Mihomo home when its copies differ. "Differ", not
/// "older": switching back to a cached source installs files with an earlier date.
pub fn seed_mihomo_home(cores_dir: &Path, home: &Path) {
    for (src, dst) in [("geoip.dat", "GeoIP.dat"), ("geosite.dat", "GeoSite.dat")] {
        let from = cores_dir.join(src);
        let to = home.join(dst);
        match stamp(&from) {
            Some(f) if stamp(&to) != Some(f) || !same_file(&from, &to) => {
                let _ = place(&from, &to);
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_stalled_download_times_out() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/geoip.dat", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            // Read the request before answering it.
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut [0u8; 1024]).await.unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\nabc").await.unwrap();
            // Then go quiet, keeping the connection open.
            tokio::time::sleep(std::time::Duration::from_secs(30)).await;
        });
        let client = big_client(None, std::time::Duration::from_millis(500)).unwrap();
        let started = std::time::Instant::now();
        let r = async { client.get(&url).send().await?.bytes().await }.await;
        let e = r.expect_err("a stalled body must fail");
        assert!(e.is_timeout(), "{e:?}");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[tokio::test]
    async fn a_slow_but_steady_download_is_not_cut_off() {
        use tokio::io::AsyncWriteExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/geoip.dat", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            // Read the request before answering it.
            let _ = tokio::io::AsyncReadExt::read(&mut s, &mut [0u8; 1024]).await.unwrap();
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n").await.unwrap();
            for _ in 0..10 {
                s.write_all(b"x").await.unwrap();
                s.flush().await.unwrap();
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
        });
        // Longer overall than the read timeout, but never silent for that long.
        let client = big_client(None, std::time::Duration::from_millis(500)).unwrap();
        let data = client.get(&url).send().await.unwrap().bytes().await.unwrap();
        assert_eq!(data.len(), 10);
    }

    fn fake_install(dir: &Path, source: &GeoSource, age_secs: i64) {
        // A minimal valid geodata file: one entry named "private".
        let file = [0x0a, 0x09, 0x0a, 0x07, b'p', b'r', b'i', b'v', b'a', b't', b'e'];
        for f in FILES {
            std::fs::write(dir.join(f), file).unwrap();
        }
        let m = Marker { source: source.id(), verified: true, updated_at: now() - age_secs };
        std::fs::write(dir.join(MARKER), serde_json::to_vec(&m).unwrap()).unwrap();
    }

    /// A file of routing data with one category.
    fn data(category: &str) -> Vec<u8> {
        let n = category.len() as u8;
        [&[0x0a, n + 2, 0x0a, n][..], category.as_bytes()].concat()
    }

    /// A local server with a release listing and the two files, noting what is asked of it.
    #[derive(Clone, Default)]
    struct Site {
        base: String,
        pages: std::sync::Arc<std::sync::Mutex<HashMap<String, Vec<u8>>>>,
        /// Pages whose answer breaks off before it is complete.
        cut: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
        asked: std::sync::Arc<std::sync::Mutex<Vec<String>>>,
    }

    impl Site {
        async fn start() -> Site {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let site = Site { base: format!("http://{}", listener.local_addr().unwrap()), ..Default::default() };
            let served = site.clone();
            tokio::spawn(async move {
                loop {
                    let (mut s, _) = listener.accept().await.unwrap();
                    let site = served.clone();
                    tokio::spawn(async move {
                        let mut request = Vec::new();
                        let mut buf = [0u8; 1024];
                        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                            match s.read(&mut buf).await {
                                Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                                _ => return,
                            }
                        }
                        let path = String::from_utf8_lossy(&request).split_whitespace().nth(1).unwrap().to_string();
                        site.asked.lock().unwrap().push(path.clone());
                        let body = site.pages.lock().unwrap().get(&path).cloned();
                        let missing = if site.cut.lock().unwrap().contains(&path) { 100 } else { 0 };
                        let status = if body.is_some() { "200 OK" } else { "404 Not Found" };
                        let body = body.unwrap_or_default();
                        let head = format!("HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len() + missing);
                        let _ = s.write_all(head.as_bytes()).await;
                        let _ = s.write_all(&body).await;
                        let _ = s.shutdown().await;
                    });
                }
            });
            site
        }

        fn set(&self, path: &str, body: impl Into<Vec<u8>>) {
            self.pages.lock().unwrap().insert(path.into(), body.into());
        }

        /// Serve these two files, with a release listing that has their digests.
        fn publish(&self, geoip: &str, geosite: &str) {
            let assets: Vec<_> = FILES
                .iter()
                .zip([geoip, geosite])
                .map(|(name, category)| {
                    self.set(&format!("/{name}"), data(category));
                    serde_json::json!({ "name": name, "size": data(category).len(), "digest": format!("sha256:{}", fetch::sha256_hex(&data(category))) })
                })
                .collect();
            self.set("/release", serde_json::json!({ "assets": assets }).to_string());
        }

        /// The paths asked for since the last look.
        fn asked(&self) -> Vec<String> {
            std::mem::take(&mut self.asked.lock().unwrap())
        }

        fn urls(&self) -> (String, String) {
            (format!("{}/geoip.dat", self.base), format!("{}/geosite.dat", self.base))
        }

        /// [`update`] of a source whose digests this server publishes.
        async fn update(&self, cores: &Path) -> Result<Marker, Error> {
            let source = GeoSource::Runetfreedom;
            download_from(cores, &source, Some(&format!("{}/release", self.base)), self.urls(), None).await?;
            install_downloaded(cores, &source)
        }
    }

    /// Every file in the cache of the tests' source and in use, as it reads now.
    fn on_disk(cores: &Path) -> Vec<Option<Vec<u8>>> {
        [cache_dir(cores, &GeoSource::Runetfreedom), cores.to_path_buf()]
            .iter()
            .flat_map(|d| FILES.iter().chain([&MARKER]).map(|f| std::fs::read(d.join(f)).ok()))
            .collect()
    }

    /// Both places hold `geoip` and `geosite`, and no temporary file is left behind.
    fn assert_holds(cores: &Path, geoip: &str, geosite: &str) {
        for dir in [cache_dir(cores, &GeoSource::Runetfreedom), cores.to_path_buf()] {
            assert_eq!(std::fs::read(dir.join("geoip.dat")).unwrap(), data(geoip), "{}", dir.display());
            assert_eq!(std::fs::read(dir.join("geosite.dat")).unwrap(), data(geosite), "{}", dir.display());
            let left: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name()).filter(|n| n.to_string_lossy().ends_with(".tmp")).collect();
            assert!(left.is_empty(), "{left:?}");
        }
    }

    #[tokio::test]
    async fn unchanged_lists_are_not_downloaded_again() {
        let dir = tempfile::tempdir().unwrap();
        let cores = dir.path();
        let site = Site::start().await;
        site.publish("private", "ads");
        site.update(cores).await.unwrap();
        assert_eq!(site.asked(), ["/release", "/geoip.dat", "/geosite.dat"]);

        // Long past the refresh interval.
        let cache = cache_dir(cores, &GeoSource::Runetfreedom);
        let old = Marker { updated_at: now() - 30 * 86400, ..marker(&cache).unwrap() };
        write_atomic(&cache.join(MARKER), &serde_json::to_vec(&old).unwrap()).unwrap();
        install(&cache, cores).unwrap();
        for _ in 0..2 {
            let m = site.update(cores).await.unwrap();
            assert_eq!(site.asked(), ["/release"]);
            assert!(m.verified && now() - m.updated_at < 60, "{m:?}");
            assert!(is_fresh(cores, &GeoSource::Runetfreedom).is_some() && is_fresh(&cache, &GeoSource::Runetfreedom).is_some());
            assert_holds(cores, "private", "ads");
        }
        // The copy in use and the cached one are still one file where links allow it.
        #[cfg(unix)]
        assert!(FILES.iter().all(|f| same_file(&cores.join(f), &cache.join(f))));
    }

    /// Where hard links aren't allowed, an earlier version's cached copy became a link to
    /// the installed file. Kept so, the cache would follow another source's data.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_cached_file_that_is_a_link_becomes_its_own_again() {
        let dir = tempfile::tempdir().unwrap();
        let cores = dir.path();
        let cache = cache_dir(cores, &GeoSource::Runetfreedom);
        let site = Site::start().await;
        site.publish("private", "ads");
        site.update(cores).await.unwrap();
        site.asked();
        std::fs::remove_file(cache.join("geoip.dat")).unwrap();
        std::os::unix::fs::symlink(cores.join("geoip.dat"), cache.join("geoip.dat")).unwrap();

        download_from(cores, &GeoSource::Runetfreedom, Some(&format!("{}/release", site.base)), site.urls(), None).await.unwrap();
        assert_eq!(site.asked(), ["/release"]);
        assert!(std::fs::symlink_metadata(cache.join("geoip.dat")).unwrap().is_file());
        assert_eq!(std::fs::read(cache.join("geoip.dat")).unwrap(), data("private"));
    }

    #[tokio::test]
    async fn only_the_changed_file_is_downloaded() {
        let dir = tempfile::tempdir().unwrap();
        let site = Site::start().await;
        site.publish("private", "ads");
        site.update(dir.path()).await.unwrap();
        site.asked();

        site.publish("private", "newer");
        site.update(dir.path()).await.unwrap();
        assert_eq!(site.asked(), ["/release", "/geosite.dat"]);
        assert_holds(dir.path(), "private", "newer");

        site.publish("other", "newer");
        site.update(dir.path()).await.unwrap();
        assert_eq!(site.asked(), ["/release", "/geoip.dat"]);
        assert_holds(dir.path(), "other", "newer");
    }

    #[tokio::test]
    async fn a_corrupted_local_copy_is_replaced() {
        use std::io::Write;
        let dir = tempfile::tempdir().unwrap();
        let cores = dir.path();
        let cache = cache_dir(cores, &GeoSource::Runetfreedom);
        let site = Site::start().await;
        site.publish("private", "ads");
        site.update(cores).await.unwrap();
        site.asked();
        // A file of its own in place of the one there, so the other place keeps its bytes.
        let damage = |at: &Path| write_atomic(at, b"damaged").unwrap();

        // Written into: where the two places are one file, both are damaged.
        std::fs::File::options().append(true).open(cores.join("geosite.dat")).unwrap().write_all(b"x").unwrap();
        damage(&cache.join("geosite.dat"));
        damage(&cores.join("geosite.dat"));
        site.update(cores).await.unwrap();
        assert_eq!(site.asked(), ["/release", "/geosite.dat"]);
        assert_holds(cores, "private", "ads");

        // One good copy is enough: the other is made from it.
        for bad in [cache.join("geoip.dat"), cores.join("geoip.dat")] {
            damage(&bad);
            site.update(cores).await.unwrap();
            assert_eq!(site.asked(), ["/release"], "{}", bad.display());
            assert_holds(cores, "private", "ads");
        }
        std::fs::remove_dir_all(&cache).unwrap();
        site.update(cores).await.unwrap();
        assert_eq!(site.asked(), ["/release"]);
        assert_holds(cores, "private", "ads");
    }

    /// Write `bytes` at `at`, with a modification time `age` seconds before a fixed one.
    fn put(at: &Path, bytes: &[u8], age: u64) {
        std::fs::write(at, bytes).unwrap();
        let t = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000 - age);
        std::fs::File::options().write(true).open(at).unwrap().set_modified(t).unwrap();
    }

    #[test]
    fn a_list_is_not_read_needlessly() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("cache.dat"), dir.path().join("used.dat"));
        let wanted = data("ads");
        let look = |size: Option<u64>| {
            let mut reads = 0;
            let found = find_copy([a.clone(), b.clone()], &fetch::sha256_hex(&wanted), size, |p| {
                reads += 1;
                std::fs::read(p)
            });
            (found.held.map(|(data, _)| data), reads)
        };
        let listed = Some(wanted.len() as u64);
        let one_file = |bytes: &[u8]| {
            let _ = std::fs::remove_file(&b);
            put(&a, bytes, 60);
            std::fs::hard_link(&a, &b).unwrap();
        };
        let two_files = |bytes: &[u8]| {
            let _ = std::fs::remove_file(&b);
            put(&a, bytes, 60);
            put(&b, bytes, 60);
        };
        // Two files with one stamp pass for one only where it can't be told.
        let alike = if cfg!(unix) { 2 } else { 1 };

        // Another list upstream, of another length: neither copy can be it.
        one_file(&data("private"));
        assert_eq!(look(listed), (None, 0));
        // No size listed: one file under two names is read once.
        assert_eq!(look(None), (None, 1));
        two_files(&data("private"));
        assert_eq!(look(None), (None, alike));
        // Of the same length.
        one_file(&data("old"));
        assert_eq!(look(listed), (None, 1));
        two_files(&data("old"));
        assert_eq!(look(listed), (None, alike));
        // A damaged copy beside a good one, whether or not the length gives it away.
        put(&b, &wanted, 30);
        for damaged in [&b"xx"[..], &data("bad")] {
            put(&a, damaged, 60);
            let reads = if damaged.len() == wanted.len() { 2 } else { 1 };
            assert_eq!(look(listed), (Some(wanted.clone()), reads));
            assert_eq!(look(None), (Some(wanted.clone()), 2));
        }
        // The same with one stamp for both.
        put(&a, &data("bad"), 30);
        assert_eq!(look(listed), if cfg!(unix) { (Some(wanted.clone()), 2) } else { (None, 1) });
        // A good first copy: the second is not looked into.
        put(&a, &wanted, 30);
        assert_eq!(look(listed), (Some(wanted.clone()), 1));
    }

    /// Having the size and time of a file that checked out says nothing of a cached file's
    /// bytes: kept unread, damaged ones would be installed over the good ones.
    #[test]
    fn an_unchecked_cached_file_does_not_stay() {
        let dir = tempfile::tempdir().unwrap();
        let (to, used) = (dir.path().join("cache.dat"), dir.path().join("used.dat"));
        let wanted = data("ads");
        put(&used, &wanted, 60);
        let before = stamp(&used);
        let kept = || {
            assert_eq!(std::fs::read(&to).unwrap(), wanted);
            assert_eq!(stamp(&to), before, "with the time of the file in use");
        };

        // The cached copy can't be read, so the bytes come from the one in use.
        put(&to, &data("bad"), 60);
        let search = find_copy([to.clone(), used.clone()], &fetch::sha256_hex(&wanted), Some(wanted.len() as u64), |p| if p == to { Err(std::io::Error::other("unreadable")) } else { std::fs::read(p) });
        let (found, from) = search.held.expect("the copy in use");
        cache_file(&used, &to, &found, Some(&from), &search.other).unwrap();
        kept();

        // Downloaded whole, without a digest: the file in use turns out to have the bytes.
        put(&to, &data("bad"), 60);
        cache_file(&used, &to, &wanted, None, &[]).unwrap();
        kept();
    }

    #[tokio::test]
    async fn the_listed_size_is_gone_by() {
        let dir = tempfile::tempdir().unwrap();
        let site = Site::start().await;
        site.publish("private", "ads");
        site.update(dir.path()).await.unwrap();
        site.asked();
        // The digest of the copy held, with a size it doesn't have: not even read.
        let asset = |name: &str, category: &str, size: usize| serde_json::json!({ "name": name, "size": size, "digest": format!("sha256:{}", fetch::sha256_hex(&data(category))) });
        site.set("/release", serde_json::json!({ "assets": [asset("geoip.dat", "private", 999), asset("geosite.dat", "ads", data("ads").len())] }).to_string());
        put(&dir.path().join("geoip.dat"), &data("private"), 60);
        let before = installed(dir.path());
        site.update(dir.path()).await.unwrap();
        assert_eq!(site.asked(), ["/release", "/geoip.dat"]);
        // Not looked at before the download, so looked at after it: the same bytes.
        assert_eq!(installed(dir.path()), before);
    }

    /// A running connection is reloaded when a file in use gets another size or
    /// modification time: an update that brings the same bytes must leave both.
    #[tokio::test]
    async fn the_same_bytes_stay_the_same_file() {
        let dir = tempfile::tempdir().unwrap();
        let cores = dir.path();
        let cache = cache_dir(cores, &GeoSource::Runetfreedom);
        let site = Site::start().await;
        site.publish("private", "ads");
        site.update(cores).await.unwrap();
        let age = |dir: &Path, secs: u64| {
            for f in FILES {
                let t = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
                std::fs::File::options().write(true).open(dir.join(f)).unwrap().set_modified(t).unwrap();
            }
        };
        age(cores, 3600);
        let before = installed(cores);

        // Held only where it is in use.
        std::fs::remove_dir_all(&cache).unwrap();
        site.update(cores).await.unwrap();
        assert_eq!(installed(cores), before, "held only in use");
        // A cached copy of its own, written at another time.
        for f in FILES {
            write_atomic(&cache.join(f), &std::fs::read(cores.join(f)).unwrap()).unwrap();
        }
        age(&cache, 60);
        site.update(cores).await.unwrap();
        assert_eq!(installed(cores), before, "a separate cached copy");
        site.asked();

        // A source without digests, downloaded whole: with the cache or without.
        let (geoip, geosite) = site.urls();
        let source = GeoSource::Custom { geoip, geosite };
        for _ in 0..2 {
            update(cores, &source, None).await.unwrap();
            assert_eq!(site.asked(), ["/geoip.dat", "/geosite.dat"]);
            assert_eq!(installed(cores), before, "downloaded whole");
        }
        std::fs::remove_dir_all(cache_dir(cores, &source)).unwrap();
        update(cores, &source, None).await.unwrap();
        assert_eq!(installed(cores), before, "downloaded whole, without a cache");

        // Other bytes of the same length are another file.
        site.set("/geosite.dat", data("new"));
        update(cores, &source, None).await.unwrap();
        let after = installed(cores);
        assert_eq!(after[0], before[0]);
        assert_ne!(after[1], before[1]);
        assert_eq!(std::fs::read(cores.join("geosite.dat")).unwrap(), data("new"));
    }

    #[tokio::test]
    async fn a_failed_verification_replaces_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let cores = dir.path();
        let site = Site::start().await;
        site.publish("private", "ads");
        site.update(cores).await.unwrap();
        let before = on_disk(cores);
        site.asked();

        // The first file checks out, the second is not what the release lists.
        site.publish("other", "newer");
        site.set("/geosite.dat", data("forged"));
        let e = site.update(cores).await.unwrap_err().to_string();
        assert!(e.starts_with("geosite.dat failed its checksum check"), "{e}");
        assert_eq!(on_disk(cores), before);

        // Matching its digest but not routing data.
        site.publish("other", "newer");
        let junk = "<html>not routing data</html>";
        site.set("/geosite.dat", junk);
        let listing = |name: &str, body: &[u8]| serde_json::json!({ "name": name, "digest": format!("sha256:{}", fetch::sha256_hex(body)) });
        site.set("/release", serde_json::json!({ "assets": [listing("geoip.dat", &data("other")), listing("geosite.dat", junk.as_bytes())] }).to_string());
        let e = site.update(cores).await.unwrap_err().to_string();
        assert!(e.starts_with("geosite.dat from "), "{e}");
        assert_eq!(on_disk(cores), before);
        site.asked();

        // A release without a checksum for one file: nothing is even downloaded.
        site.set("/release", serde_json::json!({ "assets": [listing("geoip.dat", &data("other"))] }).to_string());
        let e = site.update(cores).await.unwrap_err().to_string();
        assert!(e.starts_with("the release has no checksum for geosite.dat"), "{e}");
        assert_eq!(site.asked(), ["/release"]);
        assert_eq!(on_disk(cores), before);

        // A copy taken from the installed file waits for the other file too.
        std::fs::remove_dir_all(cache_dir(cores, &GeoSource::Runetfreedom)).unwrap();
        let before = on_disk(cores);
        site.publish("private", "newer");
        site.set("/geosite.dat", data("forged"));
        assert!(site.update(cores).await.is_err());
        assert_eq!(on_disk(cores), before);
    }

    #[tokio::test]
    async fn a_broken_off_or_unreadable_download_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let site = Site::start().await;
        site.publish("private", "ads");
        site.cut.lock().unwrap().push("/geosite.dat".into());
        assert_eq!(site.update(dir.path()).await.unwrap_err().to_string(), DAMAGED);

        site.cut.lock().unwrap().clear();
        site.set("/release", "<html>blocked</html>");
        assert_eq!(site.update(dir.path()).await.unwrap_err().to_string(), DAMAGED);
        assert!(on_disk(dir.path()).iter().all(Option::is_none), "nothing was written");
    }

    #[tokio::test]
    async fn a_source_without_digests_is_downloaded_whole() {
        let dir = tempfile::tempdir().unwrap();
        let site = Site::start().await;
        site.publish("private", "ads");
        let (geoip, geosite) = site.urls();
        let source = GeoSource::Custom { geoip, geosite };
        for _ in 0..2 {
            let m = update(dir.path(), &source, None).await.unwrap();
            assert_eq!(site.asked(), ["/geoip.dat", "/geosite.dat"]);
            assert!(!m.verified);
        }
        site.cut.lock().unwrap().push("/geoip.dat".into());
        assert_eq!(update(dir.path(), &source, None).await.unwrap_err().to_string(), DAMAGED);
        assert_eq!(std::fs::read(dir.path().join("geoip.dat")).unwrap(), data("private"));
    }

    #[tokio::test]
    async fn ensure_keeps_an_old_copy_of_the_same_source() {
        let dir = tempfile::tempdir().unwrap();
        // Older than its refresh interval, but the right source: no download (this would
        // fail without network if it tried).
        fake_install(dir.path(), &GeoSource::Runetfreedom, 30 * 86400);
        let (m, downloaded) = ensure(dir.path(), &GeoSource::Runetfreedom, None).await.unwrap();
        assert!(!downloaded);
        assert_eq!(m.source, "runetfreedom");
        assert_eq!(info(dir.path(), &["private"], &[]).missing, Vec::<String>::new());
    }

    #[test]
    fn temp_names_never_collide() {
        let p = Path::new("x/geosite.dat");
        let a = crate::store::temp_path(p);
        let b = crate::store::temp_path(p);
        assert_ne!(a, b);
        assert_eq!(a.parent(), p.parent());
    }

    #[test]
    fn homes_share_one_copy_where_the_filesystem_allows() {
        let dir = tempfile::tempdir().unwrap();
        let (a, b) = (dir.path().join("a"), dir.path().join("b"));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        std::fs::write(a.join("geoip.dat"), [1u8, 2, 3]).unwrap();
        place(&a.join("geoip.dat"), &b.join("geoip.dat")).unwrap();
        assert_eq!(std::fs::read(b.join("geoip.dat")).unwrap(), [1, 2, 3]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert!(same_file(&a.join("geoip.dat"), &b.join("geoip.dat")));
            let (ma, mb) = (
                std::fs::metadata(a.join("geoip.dat")).unwrap(),
                std::fs::metadata(b.join("geoip.dat")).unwrap(),
            );
            assert_eq!((ma.dev(), ma.ino()), (mb.dev(), mb.ino()));
        }
    }

    /// Android allows no hard links: the places share one copy through symbolic links,
    /// and placing a file back over the one it links to leaves both readable.
    #[cfg(unix)]
    #[test]
    fn places_share_one_copy_without_hard_links() {
        let dir = tempfile::tempdir().unwrap();
        let (cache, cores, home) = (dir.path().join("cache.dat"), dir.path().join("geoip.dat"), dir.path().join("GeoIP.dat"));
        std::fs::write(&cache, [1u8, 2, 3]).unwrap();
        place_as(&cache, &cores, false).unwrap();
        place_as(&cores, &home, false).unwrap();
        assert!(std::fs::symlink_metadata(&cores).unwrap().file_type().is_symlink());
        assert!(same_file(&cache, &cores) && same_file(&cache, &home));
        assert_eq!(std::fs::read(&home).unwrap(), [1, 2, 3]);

        // The other way round is a link to itself in the making: nothing happens.
        place_as(&home, &cache, false).unwrap();
        place_as(&cores, &cache, false).unwrap();
        assert!(std::fs::symlink_metadata(&cache).unwrap().file_type().is_file());
        assert_eq!(std::fs::read(&home).unwrap(), [1, 2, 3]);

        // A new download replaces the file; every place reads the new one.
        write_atomic(&cache, &[9u8; 4]).unwrap();
        assert_eq!(std::fs::read(&home).unwrap(), [9u8; 4]);

        // A separate copy an earlier version left becomes a link too.
        let old = dir.path().join("old.dat");
        std::fs::write(&old, [9u8; 4]).unwrap();
        place_as(&cores, &old, false).unwrap();
        assert!(same_file(&cache, &old));
        assert!(place_as(&dir.path().join("missing.dat"), &old, false).is_err(), "nothing to link to");
        assert_eq!(std::fs::read(&old).unwrap(), [9u8; 4], "and what was there stays");
    }

    #[test]
    fn old_copies_of_other_sources_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let cores = dir.path().join("cores");
        let cache = |source: &GeoSource| cache_dir(&cores, source);
        let custom = |n: &str| GeoSource::Custom { geoip: format!("https://example.com/{n}/geoip.dat"), geosite: format!("https://example.com/{n}/geosite.dat") };
        let day = 86400;
        // In use, though long past its refresh; another source, old; a third, recent.
        for (source, age) in [(GeoSource::Runetfreedom, 30 * day), (GeoSource::Default, 30 * day), (custom("recent"), day)] {
            std::fs::create_dir_all(cache(&source)).unwrap();
            fake_install(&cache(&source), &source, age);
        }
        // A download that has not written its marker yet.
        let unfinished = cores.join("geodata-cache").join("unfinished");
        std::fs::create_dir_all(&unfinished).unwrap();
        std::fs::write(unfinished.join("geoip.dat"), [1u8]).unwrap();
        install(&cache(&GeoSource::Runetfreedom), &cores).unwrap();

        drop_stale_caches(&cores);
        assert!(cache(&GeoSource::Runetfreedom).exists(), "the source in use");
        assert!(!cache(&GeoSource::Default).exists(), "old and not in use");
        assert!(cache(&custom("recent")).exists(), "still current: switching back needs no download");
        assert!(unfinished.exists());
        assert_eq!(marker(&cores).unwrap().source, "runetfreedom");
        assert!(FILES.iter().all(|f| std::fs::read(cores.join(f)).is_ok()), "the active files still read");
    }

    #[test]
    fn old_separate_copies_are_linked_again() {
        let dir = tempfile::tempdir().unwrap();
        let cores = dir.path().join("cores");
        let cache = cores.join("geodata-cache").join("x");
        let home = dir.path().join("home");
        for d in [&cache, &home] {
            std::fs::create_dir_all(d).unwrap();
        }
        let t = std::time::SystemTime::now() - std::time::Duration::from_secs(60);
        for (dir, name) in [(&cores, "geoip.dat"), (&cache, "geoip.dat"), (&home, "GeoIP.dat")] {
            let f = std::fs::File::create(dir.join(name)).unwrap();
            std::io::Write::write_all(&mut &f, &[7u8; 64]).unwrap();
            f.set_modified(t).unwrap();
        }
        share_cached_copies(&cores);
        seed_mihomo_home(&cores, &home);
        assert_eq!(std::fs::read(home.join("GeoIP.dat")).unwrap(), [7u8; 64]);
        #[cfg(unix)]
        {
            assert!(same_file(&cores.join("geoip.dat"), &cache.join("geoip.dat")));
            assert!(same_file(&cores.join("geoip.dat"), &home.join("GeoIP.dat")));
        }
    }
}

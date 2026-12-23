//! File-only operations for the service's protected installer bundle.

use std::fs::{self, File};
use std::io;
use std::path::Path;
use std::time::Duration;

use kova_core::options::GeoSource;
use kova_engine::geodata::{self, Marker};

/// A missing bundle leaves the service's pinned download alone. Return the open
/// source at offset zero when setup needs to install or replace the service copy.
pub(super) fn replacement(bundle: &Path, installed: &Path, digest: &str) -> io::Result<Option<File>> {
    if digest.is_empty() {
        return Ok(None);
    }
    let source = match File::open(bundle) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    // Two identical copies are not proof that either one is trusted.
    verify_digest(bundle, digest)?;
    if verify_digest(installed, digest).is_ok() {
        return Ok(None);
    }
    Ok(Some(source))
}

/// Only a digest compiled into the app can authorize a replacement.
pub(super) fn verify_digest(path: &Path, expected: &str) -> io::Result<()> {
    if kova_engine::service::file_sha256(path).as_deref() != Some(expected) {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "bundled Mihomo failed its checksum check"));
    }
    Ok(())
}

/// A packaged service always has a digest. A locally built service with
/// SYSTEM rights can only learn it from its own pinned download, once per
/// process. A development console may use a preinstalled test core.
pub(super) struct CoreTrust {
    expected: std::sync::OnceLock<String>,
    installed: bool,
}

impl CoreTrust {
    pub(super) fn new(digest: &str, installed: bool) -> Self {
        let expected = std::sync::OnceLock::new();
        if !digest.is_empty() {
            let _ = expected.set(digest.to_owned());
        }
        Self { expected, installed }
    }

    pub(super) async fn verify(&self, path: &Path) -> Result<(), String> {
        if !path.is_file() {
            return Err("Mihomo is missing".into());
        }
        let Some(expected) = self.expected.get().cloned() else {
            return if self.installed { Err("Mihomo needs a pinned download".into()) } else { Ok(()) };
        };
        let path = path.to_owned();
        tokio::task::spawn_blocking(move || verify_digest(&path, &expected))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())
    }

    /// A custom installation outside Program Files cannot supply a replacement.
    /// The caller serializes downloads and always uses the pinned archive.
    pub(super) async fn ensure(&self, path: &Path, force: bool, download: impl Future<Output = Result<String, String>>) -> Result<Option<String>, String> {
        if !force && self.verify(path).await.is_ok() {
            return Ok(None);
        }
        let tag = download.await?;
        if self.expected.get().is_none() {
            let hash = kova_engine::service::file_sha256(path).ok_or("could not hash the pinned Mihomo download")?;
            let _ = self.expected.set(hash);
        }
        self.verify(path).await?;
        Ok(Some(tag))
    }
}

/// Publish a complete, verified file in one rename on the same volume. A failed
/// create must never clean up a file belonging to a different setup process.
pub(super) fn refresh(bundle: &Path, installed: &Path, digest: &str, verify: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let Some(mut source) = replacement(bundle, installed, digest)? else { return Ok(()) };
    let stage = kova_engine::store::temp_path(installed);
    let mut output = File::options().write(true).create_new(true).open(&stage)?;
    let publish = || {
        let expected = source.metadata()?.len();
        if io::copy(&mut source, &mut output)? != expected {
            return Err(io::Error::other("incomplete Mihomo copy"));
        }
        output.sync_all()?;
        drop(output);
        verify(&stage)?;
        verify_digest(&stage, digest)?;
        fs::rename(&stage, installed)
    };
    publish().inspect_err(|_| {
        let _ = fs::remove_file(&stage);
    })
}

/// Seed only missing files. Once either half comes from the installer, the
/// old source and verification flag no longer describe the installed pair.
pub(super) fn seed_data(bundle: &Path, installed: &Path) {
    let mut copied = 0;
    for name in kova_engine::geodata::FILES {
        let path = installed.join(name);
        if path.try_exists().unwrap_or(true) {
            continue;
        }
        let Ok(mut source) = File::open(bundle.join(name)) else { continue };
        if kova_engine::geodata::invalidate_marker(installed).is_err() {
            continue;
        }
        let Ok(mut output) = File::options().write(true).create_new(true).open(&path) else { continue };
        if matches!(io::copy(&mut source, &mut output), Ok(n) if n > 0) {
            copied += 1;
        } else {
            drop(output);
            let _ = fs::remove_file(path);
        }
    }
    // A repaired half may be paired with another source. Only identify a
    // complete installer pair, without claiming a publisher digest check.
    if copied == kova_engine::geodata::FILES.len() {
        let marker = kova_engine::geodata::Marker {
            source: kova_core::options::GeoSource::Default.id(),
            verified: false,
            updated_at: kova_engine::store::now(),
        };
        if let Ok(bytes) = serde_json::to_vec(&marker) {
            let _ = kova_engine::store::write_atomic(&installed.join("geodata.json"), &bytes);
        }
    }
}

/// Held while routing data is downloaded, by a start or by the refresh behind it: a
/// start that needs what a refresh is fetching waits for it and then finds it cached.
/// A refresh lets go of it before it waits for the lock on the active copy, which a
/// start holds while it waits for this one.
pub(super) static DOWNLOAD: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Make `source`'s routing data ready for a start. `Ok(true)` after a download.
///
/// `limit` is only for the standard lists, which Mihomo can also fetch itself. Rules made
/// for another source name lists only that one has (`ru-blocked`), and Mihomo doesn't
/// start without them: a limit would drop the same download again at every start.
pub(super) async fn ready_data(installed: &Path, source: &GeoSource, limit: Duration) -> Result<bool, String> {
    let standard = *source == GeoSource::Default;
    // The caller holds GEO. A refresh can be downloading for minutes, but
    // cannot replace these files until the run has linked them. Unmarked
    // installer pairs from before 0.8.3 are usable only for the default source.
    if geodata::marker(installed).map_or(standard, |m| m.source == source.id())
        && geodata::FILES.iter().all(|f| installed.join(f).is_file())
    {
        return Ok(false);
    }
    let ensure = async {
        let _one = DOWNLOAD.lock().await;
        geodata::ensure(installed, source, None).await.map(|(_, downloaded)| downloaded).map_err(|e| e.to_string())
    };
    if !standard {
        return ensure.await;
    }
    tokio::time::timeout(limit, ensure).await.unwrap_or_else(|_| Err("timed out".into()))
}

/// Whether the active copy should be fetched again behind a running core: it is old, or
/// not `source`'s (the start used what was there).
pub(super) fn refresh_due(active: Option<&Marker>, source: &GeoSource, now: i64) -> bool {
    active.is_none_or(|m| m.source != source.id() || now - m.updated_at > geodata::max_age(source))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshes_missing_and_different_cores_but_skips_absent_and_identical_bundles() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("bundled");
        let installed = root.path().join("installed");
        let mut bytes = vec![1; 128 * 1024 + 1];
        let digest = |data: &[u8]| kova_engine::fetch::sha256_hex(data);
        assert!(replacement(&bundle, &installed, &digest(&bytes)).unwrap().is_none());
        fs::write(&bundle, &bytes).unwrap();
        assert!(replacement(&bundle, &installed, &digest(&bytes)).unwrap().is_some());
        refresh(&bundle, &installed, &digest(&bytes), |_| Ok(())).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), bytes);
        refresh(&bundle, &installed, &digest(&bytes), |_| panic!("identical core was staged")).unwrap();

        // A same-size replacement must also be detected.
        *bytes.last_mut().unwrap() = 2;
        fs::write(&bundle, &bytes).unwrap();
        assert!(replacement(&bundle, &installed, &digest(&bytes)).unwrap().is_some());
        refresh(&bundle, &installed, &digest(&bytes), |_| Ok(())).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), bytes);
        assert!(replacement(&bundle, &installed, &digest(&bytes)).unwrap().is_none());
        fs::remove_file(&bundle).unwrap();
        refresh(&bundle, &installed, &digest(&bytes), |_| panic!("missing bundle was staged")).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), bytes);
    }

    #[test]
    fn failed_refresh_keeps_the_previous_core_and_removes_only_its_stage() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("bundled");
        let installed = root.path().join("installed");
        fs::write(&installed, b"old").unwrap();
        fs::write(&bundle, b"upgrade").unwrap();
        let digest = kova_engine::fetch::sha256_hex(b"upgrade");
        let error = refresh(&bundle, &installed, &digest, |stage| {
            assert_eq!(fs::read(stage)?, b"upgrade");
            assert_eq!(fs::read(&installed)?, b"old");
            Err(io::Error::other("verification failed"))
        }).unwrap_err();
        assert_eq!(error.to_string(), "verification failed");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
        // Changing the stage even after the initial copy must fail.
        assert!(refresh(&bundle, &installed, &digest, |stage| fs::write(stage, b"changed")).is_err());
        assert_eq!(fs::read(&installed).unwrap(), b"old");
        fs::write(&bundle, b"").unwrap();
        assert!(refresh(&bundle, &installed, &digest, |_| Ok(())).is_err());
        assert_eq!(fs::read(&installed).unwrap(), b"old");
    }

    #[test]
    fn damaged_bundle_or_unbundled_build_cannot_replace_the_service_core() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("bundled");
        let installed = root.path().join("installed");
        fs::write(&installed, b"working").unwrap();
        let digest = kova_engine::fetch::sha256_hex(b"upgrade");
        for bad in [b"up".as_slice(), b"upgradE"] {
            fs::write(&bundle, bad).unwrap();
            let error = refresh(&bundle, &installed, &digest, |_| Ok(())).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&installed).unwrap(), b"working");
            assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
        }
        fs::write(&bundle, b"upgrade").unwrap();
        refresh(&bundle, &installed, "", |_| panic!("unbundled build staged a file")).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), b"working");
    }

    #[test]
    fn identical_tampered_copies_and_a_matching_local_checksum_are_rejected() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("mihomo.exe");
        let installed = root.path().join("installed");
        let digest = kova_engine::fetch::sha256_hex(b"trusted");
        fs::write(&bundle, b"changed").unwrap();
        fs::write(&installed, b"changed").unwrap();
        fs::write(root.path().join("mihomo.exe.sha256"), kova_engine::fetch::sha256_hex(b"changed")).unwrap();
        assert!(verify_digest(&installed, &digest).is_err());
        assert!(refresh(&bundle, &installed, &digest, |_| Ok(())).is_err());
        fs::write(&bundle, b"trusted").unwrap();
        refresh(&bundle, &installed, &digest, |_| Ok(())).unwrap();
        verify_digest(&installed, &digest).unwrap();
    }

    #[tokio::test]
    async fn without_a_trusted_bundle_only_a_verified_pinned_download_can_repair_the_core() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("mihomo.exe");
        let digest = kova_engine::fetch::sha256_hex(b"pinned");
        fs::write(&installed, b"legacy").unwrap();
        let trust = CoreTrust::new(&digest, true);
        assert!(trust.verify(&installed).await.is_err());
        let failed = trust.ensure(&installed, false, async { Err("offline".into()) }).await;
        assert_eq!(failed.unwrap_err(), "offline");
        assert_eq!(fs::read(&installed).unwrap(), b"legacy");

        let download = async |bytes: &[u8]| {
            fs::write(&installed, bytes).map_err(|e| e.to_string())?;
            Ok("pinned version".to_owned())
        };
        assert!(trust.ensure(&installed, false, download(b"broken")).await.is_err());
        trust.ensure(&installed, false, download(b"pinned")).await.unwrap();
        assert_eq!(fs::read(&installed).unwrap(), b"pinned");
        let skipped = trust.ensure(&installed, false, async { panic!("valid core was downloaded again") }).await.unwrap();
        assert!(skipped.is_none());
        assert!(trust.ensure(&installed, true, download(b"broken")).await.is_err());

        // An unbundled privileged build must not bless an existing executable.
        let local = CoreTrust::new("", true);
        assert!(local.verify(&installed).await.is_err());
        local.ensure(&installed, false, download(b"pinned")).await.unwrap();
        fs::write(&installed, b"tamper").unwrap();
        assert!(local.verify(&installed).await.is_err());
        fs::remove_file(&installed).unwrap();
        local.ensure(&installed, false, download(b"pinned")).await.unwrap();
        assert_eq!(fs::read(&installed).unwrap(), b"pinned");
    }

    #[test]
    fn restoring_either_half_invalidates_only_the_active_marker() {
        let bundle = tempfile::tempdir().unwrap();
        for name in kova_engine::geodata::FILES {
            fs::write(bundle.path().join(name), b"default").unwrap();
        }
        for missing in kova_engine::geodata::FILES {
            let installed = tempfile::tempdir().unwrap();
            let dir = installed.path();
            let marker = br#"{"source":"runetfreedom","verified":true,"updated_at":42}"#;
            fs::write(dir.join("geodata.json"), marker).unwrap();
            fs::hard_link(dir.join("geodata.json"), dir.join("cached.json")).unwrap();
            for name in kova_engine::geodata::FILES {
                fs::write(dir.join(name), b"managed").unwrap();
            }
            seed_data(bundle.path(), dir);
            assert_eq!(fs::read(dir.join("geodata.json")).unwrap(), marker);
            fs::remove_file(dir.join(missing)).unwrap();
            seed_data(bundle.path(), dir);
            assert!(!dir.join("geodata.json").exists());
            assert_eq!(fs::read(dir.join("cached.json")).unwrap(), marker);
            for name in kova_engine::geodata::FILES {
                let expected = if name == missing { b"default" } else { b"managed" };
                assert_eq!(fs::read(dir.join(name)).unwrap(), expected);
            }
        }
    }

    #[test]
    fn a_failed_marker_migration_does_not_block_service_core_repair_or_other_caches() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("cores");
        let cache = dir.join("geodata-cache").join("old");
        fs::create_dir_all(&cache).unwrap();
        let legacy = br#"{"source":"custom:ip|site?token=secret","verified":false,"updated_at":42}"#;
        fs::write(cache.join("geodata.json"), legacy).unwrap();
        let active = dir.join("geodata.json");
        #[cfg(windows)]
        let _lock = {
            use std::os::windows::fs::OpenOptionsExt;
            fs::write(&active, legacy).unwrap();
            File::options().read(true).share_mode(1).open(&active).unwrap()
        };
        #[cfg(not(windows))]
        fs::create_dir(&active).unwrap();
        let source = root.path().join("mihomo.exe");
        let installed = dir.join("mihomo.exe");
        fs::write(&source, b"upgrade").unwrap();
        fs::write(&installed, b"old").unwrap();

        kova_engine::geodata::migrate_custom_markers(&dir);
        refresh(&source, &installed, &kova_engine::fetch::sha256_hex(b"upgrade"), |_| Ok(())).unwrap();
        assert_eq!(fs::read(installed).unwrap(), b"upgrade");
        assert!(!fs::read_to_string(cache.join("geodata.json")).unwrap().contains("secret"));
        #[cfg(windows)]
        assert_eq!(fs::read(active).unwrap(), legacy);
    }

    #[test]
    fn cannot_seed_under_a_marker_that_cannot_be_removed() {
        let bundle = tempfile::tempdir().unwrap();
        let installed = tempfile::tempdir().unwrap();
        fs::write(bundle.path().join("geoip.dat"), b"default").unwrap();
        fs::create_dir(installed.path().join("geodata.json")).unwrap();
        seed_data(bundle.path(), installed.path());
        assert!(!installed.path().join("geoip.dat").exists());
    }

    #[tokio::test]
    async fn a_complete_installer_pair_is_reused_offline() {
        let bundle = tempfile::tempdir().unwrap();
        let installed = tempfile::tempdir().unwrap();
        for name in kova_engine::geodata::FILES {
            fs::write(bundle.path().join(name), b"default").unwrap();
        }
        seed_data(bundle.path(), installed.path());
        let source = kova_core::options::GeoSource::Default;
        let (marker, downloaded) = kova_engine::geodata::ensure(installed.path(), &source, Some("http://127.0.0.1:1")).await.unwrap();
        assert!(!downloaded && !marker.verified);
        assert_eq!(marker.source, source.id());
    }

    /// Serves both lists, slowly; counts the downloads that were asked for.
    async fn slow_lists(chunk: Duration) -> (GeoSource, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let at = listener.local_addr().unwrap();
        let asked = std::sync::Arc::new(AtomicUsize::new(0));
        let count = asked.clone();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let _ = s.read(&mut [0; 2048]).await;
                    // One list named "private", in ten pieces.
                    let body = b"\x0a\x09\x0a\x07private".repeat(100);
                    let _ = s.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).as_bytes()).await;
                    for piece in body.chunks(body.len() / 10) {
                        tokio::time::sleep(chunk).await;
                        if s.write_all(piece).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        (GeoSource::Custom { geoip: format!("http://{at}/geoip.dat"), geosite: format!("http://{at}/geosite.dat") }, asked)
    }

    #[tokio::test]
    async fn lists_only_another_source_has_are_waited_for() {
        let installed = tempfile::tempdir().unwrap();
        for name in geodata::FILES {
            fs::write(installed.path().join(name), b"default").unwrap();
        }
        let (source, _) = slow_lists(Duration::from_millis(20)).await;
        assert_eq!(ready_data(installed.path(), &source, Duration::from_millis(50)).await, Ok(true));
        assert_eq!(geodata::marker(installed.path()).unwrap().source, source.id());
        assert_eq!(ready_data(installed.path(), &source, Duration::ZERO).await, Ok(false));
    }

    #[tokio::test]
    async fn a_matching_pair_does_not_wait_for_a_background_download() {
        let installed = tempfile::tempdir().unwrap();
        for name in geodata::FILES {
            fs::write(installed.path().join(name), b"installed").unwrap();
        }
        let _refresh = DOWNLOAD.lock().await;
        for source in [GeoSource::Default, GeoSource::Runetfreedom, GeoSource::Custom {
            geoip: "https://example.org/ip".into(), geosite: "https://example.org/site".into(),
        }] {
            let marker = Marker { source: source.id(), ..Default::default() };
            fs::write(installed.path().join("geodata.json"), serde_json::to_vec(&marker).unwrap()).unwrap();
            let ready = ready_data(installed.path(), &source, Duration::ZERO);
            assert_eq!(tokio::time::timeout(Duration::from_secs(2), ready).await.unwrap(), Ok(false));
        }
    }

    #[tokio::test]
    async fn a_start_uses_what_a_refresh_is_already_fetching() {
        let installed = tempfile::tempdir().unwrap();
        let (source, asked) = slow_lists(Duration::from_millis(20)).await;
        let refresh = async {
            let _one = DOWNLOAD.lock().await;
            geodata::download(installed.path(), &source, None).await.unwrap();
        };
        let start = async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            ready_data(installed.path(), &source, Duration::ZERO).await
        };
        assert_eq!(tokio::join!(refresh, start).1, Ok(false));
        assert_eq!(asked.load(std::sync::atomic::Ordering::SeqCst), 2, "each list once");
    }

    #[tokio::test]
    async fn an_unmarked_installer_pair_serves_now_and_is_refreshed_after() {
        let (bundle, installed) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        for name in geodata::FILES {
            fs::write(bundle.path().join(name), b"new").unwrap();
            fs::write(installed.path().join(name), b"old").unwrap();
        }
        // Repair keeps the files and can't tell where they are from.
        seed_data(bundle.path(), installed.path());
        assert!(geodata::marker(installed.path()).is_none());
        assert_eq!(ready_data(installed.path(), &GeoSource::Default, Duration::ZERO).await, Ok(false));
        assert!(refresh_due(None, &GeoSource::Default, 0));
        // Half of a pair is not enough to start with.
        fs::remove_file(installed.path().join("geoip.dat")).unwrap();
        assert!(ready_data(installed.path(), &GeoSource::Default, Duration::ZERO).await.is_err());
    }

    #[test]
    fn refreshes_an_old_copy_and_one_from_another_source() {
        let now = 100 * 24 * 3600;
        let from = |source: &GeoSource, updated_at| Marker { source: source.id(), verified: true, updated_at };
        let (standard, russia) = (GeoSource::Default, GeoSource::Runetfreedom);
        assert!(!refresh_due(Some(&from(&standard, now)), &standard, now));
        assert!(refresh_due(Some(&from(&standard, now - geodata::max_age(&standard) - 1)), &standard, now));
        assert!(refresh_due(Some(&from(&russia, now)), &standard, now));
    }

    #[test]
    fn seeds_only_missing_routing_data() {
        let bundle = tempfile::tempdir().unwrap();
        let installed = tempfile::tempdir().unwrap();
        fs::write(bundle.path().join("geoip.dat"), b"old").unwrap();
        fs::write(bundle.path().join("geosite.dat"), b"seed").unwrap();
        fs::write(bundle.path().join("other.exe"), b"ignore").unwrap();
        fs::write(installed.path().join("geoip.dat"), b"new").unwrap();
        seed_data(bundle.path(), installed.path());
        assert_eq!(fs::read(installed.path().join("geoip.dat")).unwrap(), b"new");
        assert_eq!(fs::read(installed.path().join("geosite.dat")).unwrap(), b"seed");
        assert!(!installed.path().join("other.exe").exists());
    }
}

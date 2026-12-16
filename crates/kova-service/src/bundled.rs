//! File-only operations for the service's protected installer bundle.

use std::fs::{self, File};
use std::io::{self, Read, Seek};
use std::path::Path;

/// A missing bundle leaves the service's pinned download alone. Return the open
/// source at offset zero when setup needs to install or replace the service copy.
pub(super) fn replacement(bundle: &Path, installed: &Path) -> io::Result<Option<File>> {
    let mut source = match File::open(bundle) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    let metadata = source.metadata()?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid bundled Mihomo"));
    }
    let mut current = match File::open(installed) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Some(source)),
        result => result?,
    };
    if current.metadata()?.len() != metadata.len() {
        return Ok(Some(source));
    }

    let mut a = vec![0; 64 * 1024];
    let mut b = vec![0; a.len()];
    loop {
        let n = source.read(&mut a)?;
        if n == 0 {
            return Ok(None);
        }
        current.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            source.rewind()?;
            return Ok(Some(source));
        }
    }
}

/// Publish a complete, verified file in one rename on the same volume. A failed
/// create must never clean up a file belonging to a different setup process.
pub(super) fn refresh(bundle: &Path, installed: &Path, verify: impl FnOnce(&Path) -> io::Result<()>) -> io::Result<()> {
    let Some(mut source) = replacement(bundle, installed)? else { return Ok(()) };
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
        fs::rename(&stage, installed)
    };
    publish().inspect_err(|_| {
        let _ = fs::remove_file(&stage);
    })
}

/// Routing data can be newer than the bundle. Only seed absent files.
pub(super) fn seed_data(bundle: &Path, installed: &Path) {
    let Ok(entries) = fs::read_dir(bundle) else { return };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if !name.to_string_lossy().ends_with(".dat") || !entry.path().is_file() {
            continue;
        }
        let path = installed.join(name);
        let Ok(mut source) = File::open(entry.path()) else { continue };
        let Ok(mut output) = File::options().write(true).create_new(true).open(&path) else { continue };
        if io::copy(&mut source, &mut output).is_err() {
            drop(output);
            let _ = fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refreshes_missing_and_different_cores_but_skips_absent_and_identical_bundles() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("bundled");
        let installed = root.path().join("installed");
        assert!(replacement(&bundle, &installed).unwrap().is_none());
        let mut bytes = vec![1; 128 * 1024 + 1];
        fs::write(&bundle, &bytes).unwrap();
        assert!(replacement(&bundle, &installed).unwrap().is_some());
        refresh(&bundle, &installed, |_| Ok(())).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), bytes);
        refresh(&bundle, &installed, |_| panic!("identical core was staged")).unwrap();

        // Same size, with a difference past the first comparison buffer.
        *bytes.last_mut().unwrap() = 2;
        fs::write(&bundle, &bytes).unwrap();
        assert!(replacement(&bundle, &installed).unwrap().is_some());
        refresh(&bundle, &installed, |_| Ok(())).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), bytes);
        assert!(replacement(&bundle, &installed).unwrap().is_none());
        fs::remove_file(&bundle).unwrap();
        refresh(&bundle, &installed, |_| panic!("missing bundle was staged")).unwrap();
        assert_eq!(fs::read(&installed).unwrap(), bytes);
    }

    #[test]
    fn failed_refresh_keeps_the_previous_core_and_removes_only_its_stage() {
        let root = tempfile::tempdir().unwrap();
        let bundle = root.path().join("bundled");
        let installed = root.path().join("installed");
        fs::write(&installed, b"old").unwrap();
        fs::write(&bundle, b"upgrade").unwrap();
        let error = refresh(&bundle, &installed, |stage| {
            assert_eq!(fs::read(stage)?, b"upgrade");
            assert_eq!(fs::read(&installed)?, b"old");
            Err(io::Error::other("verification failed"))
        }).unwrap_err();
        assert_eq!(error.to_string(), "verification failed");
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
        // Force the final rename to fail after a successful copy.
        assert!(refresh(&bundle, &installed, |stage| fs::remove_file(stage)).is_err());
        assert_eq!(fs::read(&installed).unwrap(), b"old");
        fs::write(&bundle, b"").unwrap();
        assert!(refresh(&bundle, &installed, |_| Ok(())).is_err());
        assert_eq!(fs::read(&installed).unwrap(), b"old");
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

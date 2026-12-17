//! Capture the digest from the verified packaging step. The service never
//! reads a checksum from the installed application at runtime.
use std::path::Path;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let cores = Path::new("../../src-tauri/resources/cores");
    let exe = cores.join("mihomo.exe");
    let digest = cores.with_extension("mihomo.exe.sha256");
    println!("cargo:rerun-if-changed={}", exe.display());
    println!("cargo:rerun-if-changed={}", digest.display());
    let hash = if exe.try_exists().expect("check for staged Mihomo") {
        let metadata = exe.metadata().expect("inspect staged Mihomo");
        assert!(metadata.is_file() && metadata.len() > 0, "invalid staged Mihomo");
        let hash = std::fs::read_to_string(digest).expect("stage Windows cores with bundle_cores before packaging");
        assert!(hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()), "invalid staged Mihomo digest");
        hash.to_ascii_lowercase()
    } else {
        // A checkout without packaged resources uses the pinned download.
        String::new()
    };
    println!("cargo:rustc-env=KOVA_BUNDLED_MIHOMO_SHA256={hash}");
}

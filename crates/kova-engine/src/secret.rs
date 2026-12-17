//! Subscription addresses and profile contents at rest. They are access keys: whoever
//! has them can use the subscription. On Windows they are sealed with DPAPI: only this
//! Windows account can open them, with no prompt and no key to lose. Elsewhere they stay
//! as files only their owner can read. A key would have to sit next to them on Linux,
//! Android keeps each app's files apart already, and on macOS the Keychain asks again
//! after every update of an app not signed by Apple (Kova's builds aren't yet), where one
//! "Deny" would leave the profiles unreadable.
//!
//! Sealed text is stored as `kova-sealed:v1:<base64>`; anything else is read as it is,
//! so files from before this change still open, and are sealed on their next save.

const PREFIX: &str = "kova-sealed:v1:";

/// Plain text is only for platforms without sealing. A DPAPI failure must never
/// replace a protected file with its plaintext contents.
pub fn seal(text: &str) -> std::io::Result<String> {
    if !available() {
        return Ok(text.to_string());
    }
    let bytes = imp::seal(text.as_bytes()).ok_or_else(|| std::io::Error::other("Windows could not encrypt the profile data. Nothing was saved"))?;
    Ok(format!("{PREFIX}{}", b64::encode(&bytes)))
}

/// The text `stored` holds. `None` when it is sealed but can't be opened here (copied
/// from another computer or account).
pub fn open(stored: &str) -> Option<String> {
    let Some(rest) = stored.strip_prefix(PREFIX) else { return Some(stored.to_string()) };
    let data = b64::decode(rest)?;
    imp::open(&data).and_then(|b| String::from_utf8(b).ok())
}

/// Whether this system seals at all (Windows).
pub fn available() -> bool {
    cfg!(windows)
}

pub fn is_sealed(stored: &str) -> bool {
    stored.starts_with(PREFIX)
}

/// 0.7.1 prefixed link errors with the first 48 characters of the input.
/// The scheme and bad port could also contain credentials. Keep the warning
/// count, but never copy any part of the old line or its dynamic error.
pub(crate) fn legacy_link_warning(warning: &str) -> Option<&'static str> {
    let numbered = |prefix: &str| prefix.strip_prefix("Line ").is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()));
    if warning.contains(": unsupported link type `") {
        return Some("Unsupported link type");
    }
    if let Some(prefix) = warning.strip_suffix(": not a share link") {
        return (!numbered(prefix)).then_some("Not a share link");
    }
    if let Some((prefix, error)) = warning.split_once(": invalid ")
        && error.contains(" link: ")
        && (!numbered(prefix) || error.contains("bad port `") || error.contains(": invalid "))
    {
        return Some("Invalid share link");
    }
    None
}

/// Public provider metadata must not repeat a subscription or redirect URL.
/// Compare HTTP requests without fragments, including URLs nested in query values.
pub(crate) fn reflects_address(text: &str, address: &reqwest::Url) -> bool {
    let mut request = address.clone();
    request.set_fragment(None);
    let embedded = |s: &str| (request.path() != "/" || request.query().is_some()) && s.contains(request.as_str());
    if embedded(text) {
        return true;
    }
    // Announcements can include a URL mid-sentence. Normalize the host and
    // default port just as for a standalone support link.
    let tokens: std::collections::HashSet<_> = request.query_pairs()
        .filter_map(|(key, value)| (key.eq_ignore_ascii_case("token") && !value.is_empty()).then_some(value))
        .collect();
    text.split_whitespace().any(|word| {
        let Some((before, _)) = word.split_once("://") else { return false };
        let start = before.trim_end_matches(|c: char| c.is_ascii_alphabetic()).len();
        let Ok(mut link) = reqwest::Url::parse(&word[start..]) else { return false };
        link.set_fragment(None);
        if link == request || embedded(link.as_str()) {
            return true;
        }
        // The title or announcement may have been cut through a long URL.
        if text.ends_with(word) && text.chars().count() == crate::fetch::MAX_METADATA_CHARS && request.as_str().starts_with(link.as_str()) {
            return true;
        }
        // Check a wrapped, percent-encoded URL and a token copied to another host.
        link.query_pairs().any(|(_, value)| embedded(&value) || tokens.contains(value.as_ref()))
    })
}

mod b64 {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;

    pub fn encode(b: &[u8]) -> String {
        STANDARD.encode(b)
    }
    pub fn decode(s: &str) -> Option<Vec<u8>> {
        STANDARD.decode(s.trim()).ok()
    }
}

#[cfg(windows)]
mod imp {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData};

    fn call(data: &[u8], protect: bool) -> Option<Vec<u8>> {
        let input = CRYPT_INTEGER_BLOB { cbData: u32::try_from(data.len()).ok()?, pbData: data.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
        // SAFETY: `input` points at `data` for the duration of the call; DPAPI allocates
        // `out` with LocalAlloc, copied out and freed below.
        let ok = unsafe {
            if protect {
                CryptProtectData(&input, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            } else {
                CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
            }
        };
        if ok == 0 || out.pbData.is_null() {
            return None;
        }
        // SAFETY: DPAPI returned `cbData` bytes at `pbData`.
        let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
        // SAFETY: allocated by DPAPI with LocalAlloc.
        unsafe { LocalFree(out.pbData.cast()) };
        Some(v)
    }

    pub fn seal(data: &[u8]) -> Option<Vec<u8>> {
        call(data, true)
    }
    pub fn open(data: &[u8]) -> Option<Vec<u8>> {
        call(data, false)
    }
}

#[cfg(not(windows))]
mod imp {
    pub fn seal(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
    pub fn open(_: &[u8]) -> Option<Vec<u8>> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_normalized_and_wrapped_subscription_urls() {
        let url = reqwest::Url::parse("https://mirror.example/sub?token=private#label").unwrap();
        for text in [
            "https://MIRROR.example:443/sub?token=private#other",
            "New mirror (HTTPS://MIRROR.example:443/sub?token=private).",
            "https://provider.example/help?url=https%3A%2F%2Fmirror.example%2Fsub%3Ftoken%3Dprivate",
            "https://provider.example/help?key=private",
        ] {
            assert!(reflects_address(text, &url));
        }
        assert!(!reflects_address("https://mirror.example/help", &url));
        assert!(!reflects_address("https://mirror.example/sub?token=another", &url));
        let long = format!("https://mirror.example/{}", "x".repeat(400));
        assert!(reflects_address(&long[..300], &reqwest::Url::parse(&long).unwrap()));
    }

    #[test]
    fn sealed_text_opens_and_plain_text_passes_through() {
        let url = "https://sub.example.com/T0kenForTests123";
        let stored = seal(url).unwrap();
        if available() {
            assert!(is_sealed(&stored), "{stored}");
            assert!(!stored.contains("T0kenForTests123"));
        }
        assert_eq!(open(&stored).as_deref(), Some(url));
        assert_eq!(open(url).as_deref(), Some(url), "files from before sealing still open");
        assert_eq!(open("kova-sealed:v1:bm90IHNlYWxlZA=="), None, "garbage doesn't pass as a link");
    }
}

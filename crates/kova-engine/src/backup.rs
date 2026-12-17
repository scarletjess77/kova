//! A backup of Kova's profiles and settings in one file, for moving to another device or
//! keeping a copy. With a password the file is encrypted (PBKDF2-HMAC-SHA256, then
//! AES-256-GCM); without one it is plain JSON, and whoever has it can use the
//! subscriptions in it.

use std::num::NonZeroU32;

use base64::Engine as _;
use ring::aead::{self, Aad, LessSafeKey, Nonce, UnboundKey};
use ring::pbkdf2;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::Error;
use crate::store::{Profile, Settings, Source};
use kova_core::subscription;

const FORMAT: u32 = 1;
/// Older versions would silently turn disabled rules back on.
const FORMAT_SWITCHED_OFF: u32 = 2;
/// Older versions would lose rule details or restore custom roots without asking.
const FORMAT_RULE_DETAILS_AND_TRUST: u32 = 3;
/// Older versions would silently discard backup URLs and disable switching on stalls.
const FORMAT_BACKUP_URLS_AND_STALL: u32 = 4;
const ITERATIONS: u32 = 600_000;

/// What a backup holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Backup {
    /// The Kova version that made it.
    pub kova: String,
    /// Unix seconds.
    pub created: i64,
    pub settings: Settings,
    pub profiles: Vec<BackupProfile>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BackupProfile {
    #[serde(flatten)]
    pub profile: Profile,
    /// The profile's content as last downloaded or edited, so it works before the
    /// first update on the new device.
    pub body: String,
}

/// The opened backup and the authority-free bodies for a restore on this device.
pub struct PreparedRestore {
    backup: Backup,
    stripped_bodies: Vec<Option<String>>,
    authorities: usize,
}

impl PreparedRestore {
    pub fn authorities(&self) -> usize {
        self.authorities
    }

    pub(crate) fn into_parts(self) -> (Backup, Vec<Option<String>>) {
        (self.backup, self.stripped_bodies)
    }
}

impl Backup {
    pub fn prepare_restore(mut self) -> Result<PreparedRestore, Error> {
        let mut authorities = 0;
        let mut stripped_bodies = Vec::with_capacity(self.profiles.len());
        for bp in &mut self.profiles {
            // No profile can be written until the entire backup has been checked.
            // Older profiles with just the original address need no new validation.
            if let Source::Remote { url, backup_urls, .. } = &bp.profile.source
                && !backup_urls.is_empty()
            {
                crate::engine::subscription_addresses(url, backup_urls)?;
            }
            let mut stripped = None;
            if let Ok(parsed) = subscription::parse(&bp.body) {
                // Older backups have no consent record. The format comes from the
                // actual body, so backup metadata cannot select a different runner.
                bp.profile.format = parsed.format;
                match bp.profile.source {
                    Source::Local => {
                        if let Some((count, body)) = subscription::without_certificate_authorities(&bp.body, &parsed)? {
                            authorities += count;
                            stripped = Some(body);
                        }
                    }
                    Source::Remote { .. } => {
                        if let Some((_, body)) = subscription::without_xray_certificate_authorities(&bp.body, parsed.format) {
                            bp.body = body;
                        }
                    }
                }
            }
            stripped_bodies.push(stripped);
        }
        Ok(PreparedRestore { backup: self, stripped_bodies, authorities })
    }
}

/// The file: a marker, then the backup or its encrypted form.
#[derive(Serialize, Deserialize)]
struct File {
    kova_backup: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup: Option<Backup>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    encrypted: Option<Sealed>,
}

#[derive(Serialize, Deserialize)]
struct Sealed {
    kdf: String,
    iterations: u32,
    salt: String,
    nonce: String,
    data: String,
}

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

fn key(password: &str, salt: &[u8], iterations: u32) -> Result<LessSafeKey, Error> {
    let rounds = NonZeroU32::new(iterations).ok_or_else(not_a_backup)?;
    let mut k = [0u8; 32];
    pbkdf2::derive(pbkdf2::PBKDF2_HMAC_SHA256, rounds, salt, password.as_bytes(), &mut k);
    Ok(LessSafeKey::new(UnboundKey::new(&aead::AES_256_GCM, &k).map_err(|_| Error::Other("could not make the key".into()))?))
}

fn json_error(e: serde_json::Error) -> Error {
    Error::Other(e.to_string())
}

fn not_a_backup() -> Error {
    Error::Other("This is not a Kova backup".into())
}

/// Use the oldest format that preserves all settings in this backup.
fn required_format(b: &Backup) -> u32 {
    if b.settings.core.switch_on_stall || b.profiles.iter().any(|p| {
        matches!(&p.profile.source, Source::Remote { backup_urls, .. } if !backup_urls.is_empty())
    }) {
        return FORMAT_BACKUP_URLS_AND_STALL;
    }
    let rules = &b.settings.core.custom_rules;
    let has_details = rules.iter().any(|r| r.server.is_some() || r.note.is_some() || r.group.is_some());
    let has_authorities = b.profiles.iter().any(|p| {
        // A missing body is exported as empty text and cannot carry certificates.
        if p.body.trim_matches(|c: char| c.is_whitespace() || c == '\u{feff}').is_empty() {
            return false;
        }
        let Ok(parsed) = subscription::parse(&p.body) else { return true };
        subscription::without_certificate_authorities(&p.body, &parsed).map_or(true, |result| result.is_some())
    });
    if has_details || has_authorities {
        FORMAT_RULE_DETAILS_AND_TRUST
    } else if rules.iter().any(|r| r.disabled) {
        FORMAT_SWITCHED_OFF
    } else {
        FORMAT
    }
}

/// The backup as file text; encrypted when `password` is given and not empty.
pub fn write(b: &Backup, password: Option<&str>) -> Result<String, Error> {
    let format = required_format(b);
    let file = match password.filter(|p| !p.is_empty()) {
        None => File { kova_backup: format, backup: Some(b.clone()), encrypted: None },
        Some(password) => {
            let rng = SystemRandom::new();
            let (mut salt, mut nonce) = ([0u8; 16], [0u8; 12]);
            rng.fill(&mut salt).and_then(|_| rng.fill(&mut nonce)).map_err(|_| Error::Other("no random numbers".into()))?;
            let mut data = serde_json::to_vec(b).map_err(json_error)?;
            key(password, &salt, ITERATIONS)?
                .seal_in_place_append_tag(Nonce::assume_unique_for_key(nonce), Aad::empty(), &mut data)
                .map_err(|_| Error::Other("could not encrypt the backup".into()))?;
            let sealed = Sealed { kdf: "pbkdf2-sha256".into(), iterations: ITERATIONS, salt: B64.encode(salt), nonce: B64.encode(nonce), data: B64.encode(data) };
            File { kova_backup: format, backup: None, encrypted: Some(sealed) }
        }
    };
    serde_json::to_string_pretty(&file).map_err(json_error)
}

fn parse(text: &str) -> Result<File, Error> {
    let file: File = serde_json::from_str(text.trim_start_matches('\u{feff}')).map_err(|_| not_a_backup())?;
    if file.kova_backup == 0 || file.kova_backup > FORMAT_BACKUP_URLS_AND_STALL {
        return Err(Error::Other("This backup is from a newer Kova. Update Kova first".into()));
    }
    Ok(file)
}

/// Whether `text` is a Kova backup that needs its password to be read.
pub fn needs_password(text: &str) -> Result<bool, Error> {
    Ok(parse(text)?.encrypted.is_some())
}

/// The backup in `text`, opened with `password` when it is encrypted.
pub fn read(text: &str, password: Option<&str>) -> Result<Backup, Error> {
    let file = parse(text)?;
    if let Some(b) = file.backup {
        return Ok(b);
    }
    let s = file.encrypted.ok_or_else(not_a_backup)?;
    let password = password.filter(|p| !p.is_empty()).ok_or_else(|| Error::Other("This backup needs its password".into()))?;
    // A file can claim any number of rounds; a sane range keeps a crafted one from
    // tying the app up.
    if s.kdf != "pbkdf2-sha256" || !(10_000..=10_000_000).contains(&s.iterations) {
        return Err(not_a_backup());
    }
    let decode = |v: &str| B64.decode(v).map_err(|_| not_a_backup());
    let (salt, nonce, mut data) = (decode(&s.salt)?, decode(&s.nonce)?, decode(&s.data)?);
    let nonce = Nonce::try_assume_unique_for_key(&nonce).map_err(|_| not_a_backup())?;
    let plain = key(password, &salt, s.iterations)?
        .open_in_place(nonce, Aad::empty(), &mut data)
        .map_err(|_| Error::Other("The password is wrong".into()))?;
    serde_json::from_slice(plain).map_err(|_| not_a_backup())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Source;
    use kova_core::subscription::Format;

    const SHARE_LINK: &str = "vless://00000000-0000-4000-8000-000000000000@example.com:443#Night%20Owl";

    fn sample() -> Backup {
        let profile = Profile {
            id: "abc123".into(),
            name: "Night Owl".into(),
            source: Source::Remote { url: "https://sub.example.com/s/test".into(), backup_urls: vec![], user_agent: None, update_hours: 12, via_proxy: true, headers: vec![crate::store::Header { name: "X-Token".into(), value: "secret".into() }] },
            format: Format::Links,
            core: Default::default(),
            node_count: 1,
            usage: None,
            updated_at: 1,
            warnings: vec![],
            support_url: None,
            announce: None,
        };
        Backup { kova: "0.0.0".into(), created: 1, settings: Settings::default(), profiles: vec![BackupProfile { profile, body: SHARE_LINK.into() }] }
    }

    fn with_backup_url() -> Backup {
        let mut b = sample();
        let mut second = b.profiles[0].clone();
        second.profile.id = "second".into();
        let Source::Remote { backup_urls, .. } = &mut second.profile.source else { unreachable!() };
        backup_urls.push("https://mirror.example.com/secret".into());
        b.profiles.push(second);
        b
    }

    #[test]
    fn backup_urls_or_stall_switch_require_format_four() {
        let mut stall = sample();
        stall.settings.core.switch_on_stall = true;
        for b in [with_backup_url(), stall] {
            for password in [None, Some("pw")] {
                let text = write(&b, password).unwrap();
                assert_eq!(parse(&text).unwrap().kova_backup, 4);
                assert_eq!(needs_password(&text).unwrap(), password.is_some());
                assert_eq!(text.contains("mirror.example.com"), password.is_none() && b.profiles.len() == 2);
                let restored = read(&text, password).unwrap();
                assert_eq!(restored.settings.core.switch_on_stall, b.settings.core.switch_on_stall);
                assert_eq!(restored.profiles.len(), b.profiles.len());
                for (actual, expected) in restored.profiles.iter().zip(&b.profiles) {
                    assert_eq!(actual.profile.source, expected.profile.source);
                }
            }
        }
    }

    #[test]
    fn old_backups_without_the_new_fields_keep_their_format() {
        use kova_core::options::{Rule, RuleKind};
        let mut b = sample();
        for format in 1..=3 {
            if format == 2 {
                b.settings.core.custom_rules.push(Rule { disabled: true, ..Rule::new(RuleKind::Domain, "a.example", "DIRECT") });
            } else if format == 3 {
                b.settings.core.custom_rules[0].note = Some("Work".into());
            }
            let mut file = serde_json::json!({ "kova_backup": format, "backup": b });
            file["backup"]["settings"]["core"].as_object_mut().unwrap().remove("switch_on_stall");
            let restored = read(&file.to_string(), None).unwrap();
            assert!(!restored.settings.core.switch_on_stall);
            assert_eq!(restored.profiles[0].profile.source, b.profiles[0].profile.source);
            assert_eq!(parse(&write(&restored, None).unwrap()).unwrap().kova_backup, format);
        }
    }

    #[test]
    fn plain_backup_reads_back() {
        let text = write(&sample(), None).unwrap();
        assert!(!needs_password(&text).unwrap());
        let b = read(&text, None).unwrap();
        assert_eq!(b.profiles[0].profile.name, "Night Owl");
        assert_eq!(b.profiles[0].body, SHARE_LINK);
    }

    #[test]
    fn encrypted_backup_needs_the_right_password() {
        let text = write(&sample(), Some("correct horse")).unwrap();
        assert!(needs_password(&text).unwrap());
        assert!(!text.contains("sub.example.com"));
        assert!(read(&text, None).unwrap_err().to_string().contains("needs its password"));
        assert!(read(&text, Some("wrong")).unwrap_err().to_string().contains("password is wrong"));
        assert_eq!(read(&text, Some("correct horse")).unwrap().profiles[0].profile.source, sample().profiles[0].profile.source);
    }

    #[test]
    fn a_backup_with_a_rule_switched_off_is_of_a_newer_format() {
        use kova_core::options::{Rule, RuleKind};
        let rule = |disabled| Rule { disabled, ..Rule::new(RuleKind::Domain, "a.example", "DIRECT") };
        let format = |text: &str| serde_json::from_str::<serde_json::Value>(text).unwrap()["kova_backup"].as_u64().unwrap();
        let mut b = sample();
        b.settings.core.custom_rules = vec![rule(false)];
        for password in [None, Some("pw")] {
            let text = write(&b, password).unwrap();
            assert_eq!(format(&text), u64::from(FORMAT), "{password:?}");
            assert_eq!(read(&text, password).unwrap().settings.core.custom_rules, b.settings.core.custom_rules);
        }
        b.settings.core.custom_rules.push(rule(true));
        for password in [None, Some("pw")] {
            let text = write(&b, password).unwrap();
            assert_eq!(format(&text), u64::from(FORMAT_SWITCHED_OFF), "{password:?}");
            assert_eq!(read(&text, password).unwrap().settings.core.custom_rules, b.settings.core.custom_rules);
            // What Kova 0.5 does with it: it knows format 1 only.
            assert!(FORMAT < format(&text) as u32);
        }
        b.profiles[0].body.clear();
        assert_eq!(format(&write(&b, None).unwrap()), u64::from(FORMAT_SWITCHED_OFF));
        b.settings.core.custom_rules.clear();
        assert_eq!(format(&write(&b, None).unwrap()), u64::from(FORMAT));
        b.profiles[0].body = r#"{"outbounds":[{"streamSettings":{"tlsSettings":{"certificates":["#.into();
        assert_eq!(format(&write(&b, None).unwrap()), u64::from(FORMAT_RULE_DETAILS_AND_TRUST));
        assert!(read(r#"{"kova_backup": 5}"#, None).unwrap_err().to_string().contains("newer Kova"));
    }

    #[test]
    fn backups_with_rule_details_or_custom_roots_need_the_newer_reader() {
        use kova_core::options::{Rule, RuleKind};
        let mut b = sample();
        let mut rule = Rule::new(RuleKind::Domain, "a.example", "DIRECT");
        rule.note = Some("Only on weekdays".into());
        rule.group = Some("Work".into());
        b.settings.core.custom_rules.push(rule);
        let text = write(&b, None).unwrap();
        assert_eq!(parse(&text).unwrap().kova_backup, FORMAT_RULE_DETAILS_AND_TRUST);
        assert_eq!(read(&text, None).unwrap().settings.core.custom_rules, b.settings.core.custom_rules);
        b.settings.core.custom_rules.clear();
        b.profiles[0].profile.source = Source::Local;
        b.profiles[0].body = "proxies: [{name: A, type: socks5, server: a.example, port: 1080}]\ntls: {custom-certifactes: [roots.pem]}".into();
        let text = write(&b, None).unwrap();
        assert_eq!(parse(&text).unwrap().kova_backup, FORMAT_RULE_DETAILS_AND_TRUST);
        assert_eq!(read(&text, None).unwrap().prepare_restore().unwrap().authorities(), 1);
    }

    #[test]
    fn other_files_are_not_backups() {
        assert!(needs_password("proxies: []").is_err());
        assert!(read(r#"{"kova_backup": 9}"#, None).unwrap_err().to_string().contains("newer Kova"));
    }
}

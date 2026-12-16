//! A backup made on one install restores on another: profiles with their content, the
//! settings, and nothing twice.

use kova_core::options::{PROXY, Rule, RuleKind};
use kova_engine::Engine;

const LINK: &str = "vless://00000000-0000-4000-8000-000000000000@203.0.113.10:443?security=reality&sni=example.com&pbk=AAAA&sid=01&type=tcp#Test%20node";

#[tokio::test]
async fn backup_moves_profiles_and_settings() {
    let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let from = Engine::new(a.path()).unwrap();
    let mine = from.add_profile(LINK, Some("Mine".into())).await.unwrap();
    from.set_favorites(vec![format!("{}/Test node", mine.id), "combined/Other".into()]).await.unwrap();
    let mut s = from.settings();
    s.language = "fa".into();
    let (id, name) = from.rule_servers().unwrap().into_iter().next().unwrap();
    let token = format!("{id}/{name}");
    s.core.custom_rules = vec![
        Rule { server: Some(token.clone()), ..Rule::new(RuleKind::Domain, "specific.example", PROXY) },
        Rule::new(RuleKind::Domain, "legacy.example", token.clone()),
    ];
    from.update_settings(s).await.unwrap();
    let text = from.export_backup(Some("secret")).unwrap();

    let to = Engine::new(b.path()).unwrap();
    let device = to.settings().device_id;
    let backup = kova_engine::backup::read(&text, Some("secret")).unwrap();
    assert_eq!(to.import_backup(backup.clone(), true).await.unwrap(), (1, 0));

    let profiles = to.profiles();
    assert_eq!(profiles.len(), 1);
    assert_eq!(profiles[0].name, "Mine");
    assert_eq!(to.profile_content(&profiles[0].id).unwrap(), LINK);
    assert_eq!(to.settings().active_profile.as_deref(), Some(profiles[0].id.as_str()));
    assert_eq!(to.settings().language, "fa");
    let (id, name) = to.rule_servers().unwrap().into_iter().next().unwrap();
    let restored_token = format!("{id}/{name}");
    assert_ne!(token, restored_token);
    let rules = to.settings().core.custom_rules;
    assert_eq!(rules[0].target, PROXY);
    assert_eq!(rules[0].server.as_deref(), Some(restored_token.as_str()));
    assert_eq!(rules[1].target, token);
    assert_eq!(rules[1].server, None);
    // Favorites follow the profile to its new id.
    assert_eq!(to.settings().favorites, vec![format!("{}/Test node", profiles[0].id), "combined/Other".to_string()]);
    // Each install keeps its own device ID, which providers count devices by.
    assert_eq!(to.settings().device_id, device);

    // The same backup again adds nothing.
    assert_eq!(to.import_backup(backup, true).await.unwrap(), (0, 1));
    assert_eq!(to.profiles().len(), 1);
    assert_eq!(to.settings().favorites.len(), 2);
}

#[tokio::test]
async fn fresh_restore_keeps_enabled_rules_that_passed_older_validation() {
    use kova_engine::backup::Backup;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(dir.path()).unwrap();
    let mut settings = engine.settings();
    settings.system_proxy = false;
    settings.core.custom_rules = vec![
        Rule::new(RuleKind::IpCidr, "::ffff:192.0.2.0/0", "REJECT"),
        Rule::new(RuleKind::IpCidr, "::ffff:192.0.2.0/95", "REJECT"),
        Rule::new(RuleKind::DomainSuffix, "one，two.test", "REJECT"),
    ];
    let rules = settings.core.custom_rules.clone();

    let error = engine.update_settings(settings.clone()).await.unwrap_err();
    assert!(error.to_string().contains("/96 through /128"), "{error}");
    assert!(engine.settings().core.custom_rules.is_empty());

    let backup = Backup { kova: "0.6.1".into(), created: 1, settings, profiles: vec![] };
    assert_eq!(engine.import_backup(backup, true).await.unwrap(), (0, 0));
    assert_eq!(engine.settings().core.custom_rules, rules);
    assert_eq!(engine.settings().core.custom_rule_places(), [Some(0), Some(1), Some(2)]);
    let reopened = Engine::new(dir.path()).unwrap();
    assert_eq!(reopened.settings().core.custom_rules, rules);
}

const MIHOMO: &str = "tls: {custom-certifactes: [first.pem, second.pem], ech-key: kept}\nproxies:\n  - {name: Test, type: socks5, server: example.com, port: 1080}\nrules: ['MATCH,DIRECT']";

#[tokio::test]
async fn local_import_waits_for_a_decision_and_decline_keeps_the_profile() {
    use kova_engine::engine::ProfileImport;

    let dir = tempfile::tempdir().unwrap();
    let engine = Engine::new(dir.path()).unwrap();
    let ProfileImport::NeedsConsent(preview) = engine.begin_profile_import(MIHOMO, None).await.unwrap() else {
        panic!("the import needs consent");
    };
    assert_eq!(preview.authorities(), 2);
    assert!(engine.profiles().is_empty());
    assert!(engine.settings().active_profile.is_none());

    let declined = engine.finish_profile_import(preview, false).await.unwrap();
    let stripped = engine.profile_content(&declined.id).unwrap();
    assert!(!stripped.contains("custom-certifactes"));
    assert!(stripped.contains("ech-key: kept"));
    assert_eq!(engine.profile_nodes(&declined.id).unwrap()[0].name, "Test");
    let direct = engine.add_profile(MIHOMO, None).await.unwrap();
    assert_eq!(engine.profile_content(&direct.id).unwrap(), stripped);
}

#[tokio::test]
async fn a_legacy_backup_requires_new_consent_without_changing_trusted_profiles() {
    use kova_core::subscription::Format;
    use kova_engine::backup::{self, Backup, BackupProfile};

    let dir = tempfile::tempdir().unwrap();
    let from = Engine::new(dir.path()).unwrap();
    let old = from.add_profile(LINK, Some("Old profile".into())).await.unwrap();
    let mut profile = old;
    // The preview uses the body, even if an old backup's format is out of sync.
    profile.format = Format::Links;
    let legacy = Backup {
        kova: "0.5.0".into(),
        created: 1,
        settings: from.settings(),
        profiles: vec![BackupProfile { profile, body: MIHOMO.into() }],
    };
    let text = backup::write(&legacy, None).unwrap();
    let open = || backup::read(&text, None).unwrap().prepare_restore().unwrap();

    let other = tempfile::tempdir().unwrap();
    let to = Engine::new(other.path()).unwrap();
    assert_eq!(open().authorities(), 2);
    assert_eq!(to.restore_backup(open(), true, true).await.unwrap(), (1, 0));
    let trusted = to.profiles()[0].id.clone();
    assert_eq!(to.profile_content(&trusted).unwrap(), MIHOMO);
    drop(to);

    let to = Engine::new(other.path()).unwrap();
    assert_eq!(to.import_backup(backup::read(&text, None).unwrap(), true).await.unwrap(), (1, 0));
    let active = to.settings().active_profile.unwrap();
    assert_ne!(active, trusted);
    assert_eq!(to.profile_content(&trusted).unwrap(), MIHOMO);
    assert!(!to.profile_content(&active).unwrap().contains("custom-certifactes"));
    assert_eq!(to.profile_nodes(&active).unwrap()[0].name, "Test");
    assert_eq!(to.restore_backup(open(), true, false).await.unwrap(), (0, 1));
}

#[tokio::test]
async fn local_share_list_consent_applies_to_the_reviewed_body() {
    use kova_engine::engine::ProfileImport;

    let dir = tempfile::tempdir().unwrap();
    let e = Engine::new(dir.path()).unwrap();
    let raw = r#"trojan://pw@example.com:443?type=xhttp&extra={"downloadSettings":{"security":"tls","tlsSettings":{"certificates":[{"usage":"verify","certificate":["test root"]}]}}}#Local"#;
    let ProfileImport::NeedsConsent(accepted) = e.begin_profile_import(raw, None).await.unwrap() else { panic!("expected a review") };
    let ProfileImport::NeedsConsent(declined) = e.begin_profile_import(raw, Some("Other import".into())).await.unwrap() else { panic!("expected a review") };
    assert_eq!(accepted.authorities(), 1);
    assert!(e.profiles().is_empty());
    let profile = e.finish_profile_import(declined, false).await.unwrap();
    let stripped = e.profile_content(&profile.id).unwrap();
    assert_eq!(profile.name, "Other import");
    assert!(!stripped.contains("test root") && !stripped.contains("test%20root"));
    assert_eq!(e.profile_nodes(&profile.id).unwrap()[0].name, "Local");
    let profile = e.finish_profile_import(accepted, true).await.unwrap();
    assert_eq!(profile.name, "Local");
    assert_eq!(e.profile_content(&profile.id).unwrap(), raw);
}

#[tokio::test]
async fn backup_acceptance_cannot_grant_remote_xray_authorities() {
    use kova_core::subscription::Format;
    use kova_engine::backup::{Backup, BackupProfile};
    use kova_engine::store::Source;

    let dir = tempfile::tempdir().unwrap();
    let e = Engine::new(dir.path()).unwrap();
    let local = e.add_profile(LINK, Some("Local template".into())).await.unwrap();
    let mut remote = local.clone();
    remote.id = "remote".into();
    remote.source = Source::Remote { url: "https://example.com/sub".into(), backup_urls: vec![], user_agent: None, update_hours: 12, via_proxy: true, headers: vec![] };
    let body = r#"{"outbounds":[{"protocol":"masque","tag":"Remote","settings":{"address":"example.com","port":443},"streamSettings":{"tlsSettings":{"certificates":[{"usage":"verify","certificate":["remote root"]}]}}}]}"#;
    let restore = Backup {
        kova: "0.5.0".into(), created: 1, settings: e.settings(), profiles: vec![
            BackupProfile { profile: local, body: MIHOMO.into() },
            BackupProfile { profile: remote, body: body.into() },
        ],
    }.prepare_restore().unwrap();
    assert_eq!(restore.authorities(), 2);
    assert_eq!(e.restore_backup(restore, false, true).await.unwrap(), (2, 0));
    let remote = e.profiles().into_iter().find(|p| matches!(p.source, Source::Remote { .. })).unwrap();
    assert_eq!(remote.format, Format::Xray);
    assert!(!e.profile_content(&remote.id).unwrap().contains("remote root"));
    assert_eq!(e.profile_nodes(&remote.id).unwrap()[0].name, "Remote");
    assert!(e.profiles().iter().any(|p| e.profile_content(&p.id).unwrap() == MIHOMO));
}

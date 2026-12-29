use super::*;
use crate::config::{DEFAULT_MAX_BACKUP_FILE_SIZE, DEFAULT_MAX_UNDO_DEPTH};
use crate::config_resolve::resolve_config_for_harness;
use serde_json::json;

fn user(doc: Value) -> ConfigTier {
    ConfigTier {
        tier: "user".into(),
        source: "synthetic user settings".into(),
        doc: doc.to_string(),
    }
}

#[test]
fn backup_ceiling_preserves_whole_block_replacement() {
    for (base, host, enabled) in [
        (
            json!({"enabled":false}),
            json!({"max_depth": 3}),
            Some(false),
        ),
        (
            json!({"enabled":false}),
            json!({"enabled": true, "max_depth": 3}),
            Some(false),
        ),
        (
            json!({"enabled":true}),
            json!({"enabled": false, "max_depth": 3}),
            Some(false),
        ),
        (
            json!({"max_file_size":9}),
            json!({"max_depth": 3}),
            Some(true),
        ),
        (
            json!({"enabled":false,"max_file_size":9}),
            json!({"max_depth": 3}),
            Some(false),
        ),
    ] {
        let tier = user(json!({"backup":base, "harnesses":{"pi":{"backup":host}}}));
        let result = resolve_config_for_harness(&[tier], Some(&Harness::Pi));
        assert!(
            result.errors.is_empty() && result.warnings.is_empty() && result.dropped.is_empty()
        );
        assert_eq!(result.config.backup.enabled, enabled);
        assert_eq!(result.config.backup.max_depth, Some(3));
        assert_eq!(
            result.config.backup.max_file_size,
            Some(DEFAULT_MAX_BACKUP_FILE_SIZE)
        );
    }
}

#[test]
fn backup_ceiling_survives_user_merge_and_project_size_stays_independent() {
    let first = user(json!({"backup":{"enabled":false,"max_depth":9}}));
    let second =
        user(json!({"backup":{"enabled":true},"harnesses":{"pi":{"backup":{"max_depth":3}}}}));
    let mut project = user(json!({"backup":{"enabled":true,"max_file_size":0}}));
    project.tier = "project".into();
    let result = resolve_config_for_harness(&[first, second, project.clone()], Some(&Harness::Pi));
    assert!(result.errors.is_empty());
    assert_eq!(result.config.backup.enabled, Some(false));
    assert_eq!(result.config.backup.max_depth, Some(3));
    assert_eq!(result.config.backup.max_file_size, Some(0));

    project.doc = json!({"backup":{"enabled":false,"max_file_size":0}}).to_string();
    let result = resolve_config_for_harness(&[project], Some(&Harness::Pi));
    assert_ne!(result.config.backup.enabled, Some(false));
    assert_eq!(result.config.backup.max_file_size, Some(0));
}

#[test]
fn backup_reader_distinguishes_omission_unusable_and_rejection() {
    use SwitchValue::*;
    for (doc, expected) in [
        ("{}", Absent),
        ("{", Rejected),
        ("[]", Rejected),
        (r#"{"backup":{"enabled":true}}"#, Value(true)),
        (r#"{"backup":{"enabled":null}}"#, Unusable),
        (r#"{"backup":{"enabled":"off"}}"#, Unusable),
        (r#"{"backup":{"enabled":false},"sandbox":12}"#, Value(false)),
        (r#"{"backup":{"enabled":true},"sandbox":12}"#, Rejected),
    ] {
        let tier = ConfigTier {
            doc: doc.into(),
            ..user(json!({}))
        };
        assert_eq!(
            read_local_history_switch(&tier, None, ConfigMode::Standalone).base,
            expected
        );
    }
}

#[test]
fn backup_reader_salvages_only_off_from_discarded_sections() {
    let tier = user(json!({
        "backup":{"enabled":false,"max_depth":0},
        "harnesses":{"pi":{"backup":{"enabled":true,"max_file_size":7}}}
    }));
    let result = resolve_config_for_harness(&[tier], Some(&Harness::Pi));
    assert!(result.errors.is_empty());
    assert!(result
        .warnings
        .iter()
        .any(|w| w.code == "invalid_config_section"));
    assert_eq!(result.config.backup.enabled, Some(false));
    assert_eq!(result.config.backup.max_depth, Some(DEFAULT_MAX_UNDO_DEPTH));
    assert_eq!(result.config.backup.max_file_size, Some(7));

    for value in [json!(false), json!("off")] {
        let tier = user(json!({
            "backup":{"enabled":true,"max_depth":9},
            "harnesses":{"pi":{"backup":{"enabled":value,"max_file_size":7},"inspect":false}}
        }));
        let pi = read_local_history_switch(&tier, Some(&Harness::Pi), ConfigMode::Standalone);
        assert!(pi.host_discarded);
        assert_eq!(
            pi.host,
            if value == json!(false) {
                SwitchValue::Value(false)
            } else {
                SwitchValue::Unusable
            }
        );
        let result = resolve_config_for_harness(&[tier], Some(&Harness::Pi));
        assert!(result.errors.is_empty());
        assert_eq!(result.config.backup.enabled, Some(false));
        assert_eq!(
            result.config.backup.max_file_size,
            Some(DEFAULT_MAX_BACKUP_FILE_SIZE)
        );
        assert_eq!(result.config.backup.max_depth, Some(9));
    }
}

#[test]
fn backup_reader_keeps_pi_hardening_rejection_host_specific() {
    let tier = |switch| {
        user(json!({
            "backup":{"enabled":true},
            "harnesses":{"pi":{"backup":{"enabled":switch}, "sandbox":{"profile":{"head":"strict"}}, "inspect":false}}
        }))
    };
    let off = tier(false);
    let pi = read_local_history_switch(&off, Some(&Harness::Pi), ConfigMode::Standalone);
    assert_eq!(pi.base, SwitchValue::Value(true));
    assert_eq!(pi.host, SwitchValue::Value(false));
    assert!(pi.host_rejected);
    let rejected = resolve_config_for_harness(&[off.clone()], Some(&Harness::Pi));
    assert_eq!(rejected.errors, ["invalid_security_config:harnesses.pi"]);
    let opencode =
        read_local_history_switch(&off, Some(&Harness::Opencode), ConfigMode::Standalone);
    assert_eq!(opencode.base, SwitchValue::Value(true));
    assert_eq!(opencode.host, SwitchValue::Absent);
    assert!(!opencode.host_rejected);
    let pi = read_local_history_switch(&tier(true), Some(&Harness::Pi), ConfigMode::Standalone);
    assert_eq!(pi.host, SwitchValue::Rejected);
    assert!(pi.host_rejected);
}

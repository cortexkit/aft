//! The runtime read boundary for the user-base local-secret opt-in.

/// Off unless the user explicitly enabled local secret delivery in the base config.
pub fn enabled(config: &aft_base::config::Config) -> bool {
    config.secrets.local_enabled()
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn enable_for_test(config: &mut aft_base::config::Config) {
    config.secrets.enable_local_for_test();
}

#[cfg(test)]
mod tests {
    use super::enabled;
    use aft_base::config::Config;
    use aft_base::config_resolve::{resolve_config_for_harness, ConfigTier};
    use aft_base::feature_config::LOCAL_SECRET_ENABLED_PATH;
    use aft_base::harness::Harness;

    fn tier(tier: &str, doc: &str) -> ConfigTier {
        ConfigTier {
            tier: tier.to_string(),
            source: format!("{tier}.jsonc"),
            doc: doc.to_string(),
        }
    }

    #[test]
    fn local_secret_setting_defaults_off_and_honors_user_booleans() {
        assert!(!enabled(&Config::default()));
        for (doc, want) in [
            ("{}", false),
            (r#"{"secrets":{"local":{"enabled":true}}}"#, true),
            (r#"{"secrets":{"local":{"enabled":false}}}"#, false),
        ] {
            let result = resolve_config_for_harness(&[tier("user", doc)], None);
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(enabled(&result.config), want);
        }
    }

    #[test]
    fn local_secret_setting_project_values_are_dropped_not_applied() {
        for user in [None, Some(false), Some(true)] {
            for project in [false, true] {
                let mut tiers = Vec::new();
                if let Some(user) = user {
                    tiers.push(tier(
                        "user",
                        &format!(r#"{{"secrets":{{"local":{{"enabled":{user}}}}}}}"#),
                    ));
                }
                tiers.push(tier(
                    "project",
                    &format!(r#"{{"secrets":{{"local":{{"enabled":{project}}}}}}}"#),
                ));
                let result = resolve_config_for_harness(&tiers, None);
                assert!(result.errors.is_empty(), "{:?}", result.errors);
                assert_eq!(enabled(&result.config), user.unwrap_or(false));
                assert!(result.dropped.iter().any(|drop| {
                    drop.key == LOCAL_SECRET_ENABLED_PATH
                        && drop.tier == "project"
                        && drop.reason.contains("only honors user-level config")
                }));
            }
        }
    }

    #[test]
    fn local_secret_setting_harness_cannot_override_user_base() {
        for harness in [Harness::Opencode, Harness::Pi] {
            for user in [None, Some(false), Some(true)] {
                let base = user
                    .map(|user| format!(r#""secrets":{{"local":{{"enabled":{user}}}}},"#))
                    .unwrap_or_default();
                for block in [false, true] {
                    let doc = format!(
                        r#"{{{base}"harnesses":{{"{}":{{"secrets":{{"local":{{"enabled":{block}}}}}}}}}}}"#,
                        harness.wire_label()
                    );
                    let result = resolve_config_for_harness(&[tier("user", &doc)], Some(&harness));
                    assert!(result.errors.is_empty(), "{:?}", result.errors);
                    assert_eq!(enabled(&result.config), user.unwrap_or(false));
                    assert!(result.dropped.iter().any(|drop| {
                        drop.key == LOCAL_SECRET_ENABLED_PATH
                            && drop.tier == "user"
                            && drop.reason.contains("only the user-tier base")
                    }));
                }
            }
        }
    }
}

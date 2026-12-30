use super::*;
use crate::config_resolve::{resolve_config_for_harness, ConfigTier};
use crate::harness::Harness;
use serde_json::json;

#[test]
fn config_fix_reports_removed_and_rewritten_names_but_not_new_names() {
    let original = r#"{
        "bash": false,
        "disabled_tools": ["aft_read", "aft_zoom"],
        "inspect": {"duplicates": {"expected_mirrors": [["src/**", "mirror/**"]]}},
        "lsp": {"idle_minutes": "never", "servers": {"rust": {"initialization_options": {}}}},
        "sandbox": {"enabled": true, "profile": {"worker": "relaxed"}},
        "search": {"rerank": {"api_key_env": "NOT VALID"}},
        "semantic": {"api_key_env": "OLD_KEY", "api_key": "{env:CURRENT_KEY}"},
        "storage": {"cache_dir": null},
        "harnesses": {"pi": {"bash": true, "semantic": {"api_key_env": "PI_KEY"}}}
    }"#;
    let migration = migrate_config_text(original, FixTier::User).unwrap();
    assert_eq!(
        migration.retired_keys,
        BTreeSet::from(
            [
                "aft_read",
                "bash",
                "inspect.duplicates.expected_mirrors",
                "lsp.idle_minutes",
                "lsp.servers.rust.initialization_options",
                "sandbox.enabled",
                "sandbox.profile.worker",
                "search.rerank.api_key_env",
                "semantic.api_key_env",
                "storage.cache_dir",
            ]
            .map(str::to_owned)
        )
    );
    let value = parse_document(&migration.text).unwrap();
    assert_eq!(value["semantic"], json!({"api_key": "{env:CURRENT_KEY}"}));
    assert_eq!(value["search"]["rerank"], json!({}));
    let second = migrate_config_text(&migration.text, FixTier::User).unwrap();
    assert!(!second.changed);
    assert!(second.retired_keys.is_empty());
}

#[test]
fn outside_project_retirement_rewrites_user_jsonc_once() {
    use crate::config::OutsideProject;

    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.jsonc");
    let source = r#"{
  // Keep the base comment.
  "restrict_to_project_root": true,
  "harnesses": {
    "pi": {
      "restrict_to_project_root": false,
      "file_access": {
        // Keep the existing section comment.
      },
    },
  },
}"#;
    let load = |harness| {
        with_backup_dir_for_test(dir.path(), || {
            crate::subc_config::read_local_cortexkit_config_tiers_for_harness(
                Some(&user),
                dir.path(),
                harness,
            )
        })
    };
    fs::write(&user, source).unwrap();
    let (tiers, outcome) = load(None);
    let Some(UserConfigMigration::Migrated { backup, .. }) = outcome else {
        panic!("expected a user rewrite, got {outcome:?}");
    };
    assert_eq!(fs::read_to_string(backup).unwrap(), source);
    let output = fs::read_to_string(&user).unwrap();
    assert_eq!(tiers[0].doc, output);
    assert!(output.contains("// Keep the base comment."), "{output}");
    assert!(
        output.contains("// Keep the existing section comment."),
        "{output}"
    );
    assert!(!output.contains("restrict_to_project_root"), "{output}");
    let value = parse_document(&output).unwrap();
    assert_eq!(value["file_access"], json!({"outside_project": "refuse"}));
    assert_eq!(
        value["harnesses"]["pi"]["file_access"],
        json!({"outside_project": "ask"})
    );
    let merged = migrate_user_config_text(
        r#"{"restrict_to_project_root":true,"file_access":{"future_leaf":"keep"}}"#,
    )
    .unwrap();
    assert_eq!(
        parse_document(&merged.text).unwrap()["file_access"],
        json!({"outside_project": "refuse", "future_leaf": "keep"})
    );
    let explicit = migrate_config_text(source, FixTier::User).unwrap();
    assert_eq!(explicit.text, output);
    assert_eq!(explicit.notes, [
        "Removed restrict_to_project_root. file_access.outside_project is set to refuse.",
        "Removed harnesses.pi.restrict_to_project_root. harnesses.pi.file_access.outside_project is set to ask.",
    ]);
    assert!(load(Some(&Harness::Pi)).1.is_none());
    assert_eq!(fs::read_to_string(&user).unwrap(), output);
    assert!(!migrate_config_text(&output, FixTier::User).unwrap().changed);
    for (harness, expected) in [
        (None, OutsideProject::Refuse),
        (Some(&Harness::Pi), OutsideProject::Ask),
    ] {
        let result = resolve_config_for_harness(&tiers, harness);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert_eq!(result.config.file_access.outside_project, expected);
    }
}

#[test]
fn outside_project_retirement_keeps_valid_new_values_regardless_of_old_value() {
    use crate::config::OutsideProject;

    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.jsonc");
    for legacy in [json!(true), json!(false), json!("invalid"), Value::Null] {
        let block = json!({"restrict_to_project_root": legacy, "file_access": {"outside_project": "allow"}});
        for doc in [block.clone(), json!({"harnesses": {"pi": block}})] {
            fs::write(&user, doc.to_string()).unwrap();
            let (tiers, migration) = with_backup_dir_for_test(dir.path(), || {
                crate::subc_config::read_local_cortexkit_config_tiers_with_migration(
                    Some(&user),
                    dir.path(),
                )
            });
            assert!(matches!(
                migration,
                Some(UserConfigMigration::Migrated { .. })
            ));
            assert!(!tiers[0].doc.contains("restrict_to_project_root"));
            let result = resolve_config_for_harness(&tiers, Some(&Harness::Pi));
            assert!(result.errors.is_empty(), "{:?}", result.errors);
            assert_eq!(
                result.config.file_access.outside_project,
                OutsideProject::Allow
            );
        }
    }
}

#[test]
fn outside_project_retirement_refuses_untranslatable_user_blocks() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.jsonc");
    for block in [
        json!({"restrict_to_project_root": "not a boolean"}),
        json!({"restrict_to_project_root": true, "file_access": 1}),
        json!({"restrict_to_project_root": true, "file_access": {"outside_project": "invalid"}}),
        json!({"restrict_to_project_root": true, "file_access": {"outside_project": null}}),
    ] {
        for (prefix, doc) in [
            ("", block.clone()),
            ("harnesses.pi.", json!({"harnesses": {"pi": block}})),
        ] {
            let text = doc.to_string();
            let old = format!("{prefix}restrict_to_project_root");
            let new = format!("{prefix}file_access.outside_project");
            let expected = format!("AFT did not change {old}. Set {new} to `allow`, `ask_to_change`, `ask` or `refuse`, then remove {old}.");
            fs::write(&user, &text).unwrap();
            let fixed = fix_files(&[(user.clone(), FixTier::User)]);
            assert_eq!(fixed[0].status, "unchanged");
            assert_eq!(fixed[0].notes, [expected.clone()]);
            let (tiers, outcome) = with_backup_dir_for_test(dir.path(), || {
                crate::subc_config::read_local_cortexkit_config_tiers_with_migration(
                    Some(&user),
                    dir.path(),
                )
            });
            assert_eq!(fs::read_to_string(&user).unwrap(), text);
            assert!(
                matches!(outcome, Some(UserConfigMigration::NotMigrated { notice, .. }) if notice == expected)
            );
            assert!(backups(dir.path()).is_empty());
            let result = resolve_config_for_harness(&tiers, Some(&Harness::Pi));
            assert_eq!(
                result.errors,
                [format!(
                    "removed_config_key:{old}; {}",
                    feature_config::RETIRED_OUTSIDE_PROJECT_NOTE
                )]
            );
        }
    }
}

#[test]
fn outside_project_retirement_repairs_other_blocks_in_a_partly_invalid_user_file() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.jsonc");
    let source = r#"{"restrict_to_project_root":true,"file_access":false,"search_index":false,
        "harnesses":{"pi":{"restrict_to_project_root":false}}}"#;
    fs::write(&user, source).unwrap();
    let (tiers, outcome) = with_backup_dir_for_test(dir.path(), || {
        crate::subc_config::read_local_cortexkit_config_tiers_with_migration(
            Some(&user),
            dir.path(),
        )
    });
    let Some(UserConfigMigration::Migrated { backup, notice, .. }) = outcome else {
        panic!("expected a partial rewrite, got {outcome:?}");
    };
    assert_eq!(fs::read_to_string(backup).unwrap(), source);
    assert!(
        notice.contains("AFT did not change restrict_to_project_root."),
        "{notice}"
    );
    assert!(
        notice.contains("Removed harnesses.pi.restrict_to_project_root."),
        "{notice}"
    );
    assert!(!notice.contains("search_index"), "{notice}");
    let value = parse_document(&tiers[0].doc).unwrap();
    assert_eq!(value["restrict_to_project_root"], true);
    assert_eq!(value["file_access"], false);
    assert_eq!(value["search_index"], false);
    assert_eq!(
        value["harnesses"]["pi"],
        json!({"file_access":{"outside_project":"ask"}})
    );
}

#[test]
fn outside_project_retirement_project_load_and_explicit_fix_keep_other_settings() {
    let dir = tempfile::tempdir().unwrap();
    let project = crate::subc_config::project_config_read_path(dir.path(), None);
    fs::create_dir(project.parent().unwrap()).unwrap();
    let source = r#"{
      // Keep this project's choices.
      "restrict_to_project_root": true, "format_on_edit": true, "search_index": false,
      "harnesses": {"pi": {"restrict_to_project_root": false, "validate_on_edit": "syntax", "semantic_search": false}}
    }"#;
    fs::write(&project, source).unwrap();
    let load = || {
        crate::subc_config::read_local_cortexkit_config_tiers_for_harness(
            None,
            dir.path(),
            Some(&Harness::Pi),
        )
    };
    let assert_project_settings = |tiers: &[ConfigTier]| {
        let result = resolve_config_for_harness(tiers, Some(&Harness::Pi));
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(result.config.format_on_edit);
        assert_eq!(result.config.validate_on_edit.as_deref(), Some("syntax"));
        assert!(!result.config.indexes.trigram);
        assert!(!result.config.indexes.semantic);
        assert_eq!(
            result.config.file_access.outside_project,
            crate::config::OutsideProject::AskToChange
        );
    };
    let (unfixed, migration) = load();
    assert!(migration.is_none());
    assert_project_settings(&unfixed);
    assert_eq!(fs::read_to_string(&project).unwrap(), source);
    let mut map = parse_document(&unfixed[0].doc)
        .unwrap()
        .as_object()
        .unwrap()
        .clone();
    let report =
        feature_config::translate_document(&mut map, feature_config::DocumentTier::Project);
    assert!(report
        .retired_keys
        .contains(&"restrict_to_project_root".into()));
    assert!(report
        .retired_keys
        .contains(&"harnesses.pi.restrict_to_project_root".into()));
    let notice = feature_config::project_retired_keys_notice(&unfixed[0].source, &report);
    assert!(
        notice.contains(feature_config::RETIRED_OUTSIDE_PROJECT_NOTE),
        "{notice}"
    );

    let targets = fix_targets(None, dir.path());
    let fixed = fix_files(&targets);
    assert_eq!(fixed[0].status, "rewritten");
    assert_eq!(fixed[0].notes, [
        "Removed restrict_to_project_root. This setting had no effect in a project file.",
        "Removed harnesses.pi.restrict_to_project_root. This setting had no effect in a project file.",
    ]);
    let current = fs::read_to_string(&project).unwrap();
    assert!(
        current.contains("// Keep this project's choices."),
        "{current}"
    );
    assert!(!current.contains("restrict_to_project_root"), "{current}");
    assert!(!current.contains("file_access"), "{current}");
    assert!(!current.contains("search_index"), "{current}");
    assert!(!current.contains("semantic_search"), "{current}");
    assert_project_settings(&load().0);
    assert_eq!(fix_files(&targets)[0].status, "unchanged");
    assert_eq!(fs::read_to_string(&project).unwrap(), current);
}

#[test]
fn sandbox_profile_cutover_matches_doctor_and_preserves_explicit_roles() {
    for (enabled, worker, head) in [(true, "strict", "strict"), (false, "standard", "off")] {
        let source = format!("{{\n// operator choice\n\"sandbox\":{{\"enabled\":{enabled},}},\n}}");
        let migrated = migrate_config_text(&source, FixTier::User).unwrap();
        assert!(migrated.changed);
        assert!(migrated.text.contains("// operator choice"));
        let value: Value =
            serde_json::from_str(&crate::jsonc::strip_jsonc(&migrated.text)).unwrap();
        assert_eq!(
            value["sandbox"]["profile"],
            json!({"worker":worker,"head":head})
        );
        assert!(value["sandbox"].get("enabled").is_none());
        assert!(
            !migrate_config_text(&migrated.text, FixTier::User)
                .unwrap()
                .changed
        );
        // The rewrite keeps the profile the old key stood for.
        let mut translated: Map<String, Value> =
            serde_json::from_str(&crate::jsonc::strip_jsonc(&source)).unwrap();
        feature_config::translate_document(&mut translated, feature_config::DocumentTier::User);
        let before = resolve_config_for_harness(
            &[ConfigTier {
                tier: "user".into(),
                source: "user".into(),
                doc: Value::Object(translated).to_string(),
            }],
            None,
        );
        assert_eq!(
            serde_json::to_value(before.config.sandbox.profile).unwrap(),
            value["sandbox"]["profile"]
        );
    }
    let migrated = migrate_config_text(r#"{"sandbox":{"enabled":true,"profile":{"head":"off"}},"harnesses":{"pi":{"sandbox":{"enabled":false,"profile":{"worker":"strict"}}}}}"#, FixTier::User).unwrap();
    let value: Value = serde_json::from_str(&migrated.text).unwrap();
    assert_eq!(
        value["sandbox"]["profile"],
        json!({"worker":"strict","head":"off"})
    );
    assert_eq!(
        value["harnesses"]["pi"]["sandbox"]["profile"],
        json!({"worker":"strict","head":"off"})
    );
}

#[test]
fn sandbox_profile_only_user_rewrite_is_once_and_empty_config_is_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    let load = || {
        with_backup_dir_for_test(dir.path(), || {
            crate::subc_config::read_local_cortexkit_config_tiers_for_harness(
                Some(&path),
                dir.path(),
                None,
            )
        })
    };
    fs::write(&path, "{}\n").unwrap();
    assert!(load().1.is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), "{}\n");
    assert!(backups(dir.path()).is_empty());

    let old = "{\"sandbox\":{\"profile\":{\n// Keep this comment\n\"worker\":\"relaxed\"}}}\n";
    let raw = parse_document(old).unwrap();
    let error =
        serde_json::from_value::<crate::config::SandboxConfig>(raw["sandbox"].clone()).unwrap_err();
    assert!(
        error.to_string().contains("unknown variant `relaxed`"),
        "{error}"
    );
    fs::write(&path, old).unwrap();
    let (tiers, migration) = load();
    let Some(UserConfigMigration::Migrated { backup, notice, .. }) = migration else {
        panic!("expected a user rewrite, got {migration:?}");
    };
    assert!(notice.contains("sandbox.profile.worker"), "{notice}");
    assert_eq!(fs::read_to_string(backup).unwrap(), old);
    let current = fs::read_to_string(&path).unwrap();
    assert_eq!(tiers[0].doc, current, "load must use the rewritten file");
    assert!(current.contains("// Keep this comment"), "{current}");
    let value = parse_document(&current).unwrap();
    assert_eq!(value["sandbox"]["profile"], json!({"worker":"standard"}));
    assert!(load().1.is_none());
    assert_eq!(fs::read_to_string(&path).unwrap(), current);
    assert_eq!(backups(dir.path()).len(), 1);
}

#[test]
fn sandbox_profile_project_relaxed_hardens_only_the_worker_without_rewrite() {
    use crate::config::SandboxMode;

    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("user.jsonc");
    fs::write(
        &user,
        r#"{"sandbox":{"profile":{"worker":"off","head":"credentials"}}}"#,
    )
    .unwrap();
    let project_dir = dir.path().join(".cortexkit");
    fs::create_dir(&project_dir).unwrap();
    let project = project_dir.join("aft.jsonc");
    let old = "{\"sandbox\":{\"profile\":{\"worker\":\"relaxed\"}}}\n";
    fs::write(&project, old).unwrap();

    let (tiers, migration) = crate::subc_config::read_local_cortexkit_config_tiers_for_harness(
        Some(&user),
        dir.path(),
        None,
    );
    assert!(migration.is_none());
    let resolved = resolve_config_for_harness(&tiers, None);
    assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
    assert_eq!(
        resolved.config.sandbox.profile.worker,
        SandboxMode::Standard
    );
    assert_eq!(
        resolved.config.sandbox.profile.head,
        SandboxMode::Credentials
    );
    assert_eq!(fs::read_to_string(&project).unwrap(), old);
}

#[test]
fn absent_sandbox_enabled_does_not_block_other_retirements_or_relocation() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("legacy.jsonc");
    let destination = dir.path().join("current").join("aft.jsonc");
    let old = r#"{"bash":{"runon_enabled":false}}"#;
    fs::write(&source, old).unwrap();
    let migration = with_backup_dir_for_test(dir.path(), || {
        migrate_user_config_to(&source, &destination, 4096, |path| fs::remove_file(path)).unwrap()
    });
    let Some(UserConfigMigration::Migrated { backup, .. }) = migration else {
        panic!("expected a relocated file, got {migration:?}");
    };
    assert!(!source.exists());
    assert_eq!(fs::read_to_string(backup).unwrap(), old);
    let current = parse_document(&fs::read_to_string(destination).unwrap()).unwrap();
    assert_eq!(current["remote_exec"]["enabled"], false);
    assert!(current["bash"].get("runon_enabled").is_none());
    assert!(current.get("sandbox").is_none());
}

#[test]
fn doctor_fix_rewrites_relaxed_sandbox_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    fs::write(
        &path,
        r#"{"harnesses":{"pi":{"sandbox":{"profile":{"worker":"strict","head":"relaxed"}}}}}"#,
    )
    .unwrap();
    let outcomes = fix_files(&[(path.clone(), FixTier::Project)]);
    assert_eq!(outcomes[0].status, "rewritten", "{outcomes:?}");
    let current = parse_document(&fs::read_to_string(path).unwrap()).unwrap();
    assert_eq!(
        current["harnesses"]["pi"]["sandbox"]["profile"],
        json!({"worker":"strict","head":"standard"})
    );
}

#[test]
fn inspect_cleanup_doctor_maps_idle_and_drops_inert_keys() {
    for (old, expected) in [(1, 5), (10, 10), (2000, 1440)] {
        let doc = json!({"idle":{"root_ttl_minutes":20,"lsp_ttl_minutes":old},"inspect":{"tier2_soft_deadline_ms":50,"max_drill_down_items":20,"enabled":false},"harnesses":{"pi":{"idle":{"lsp_ttl_minutes":old}}}}).to_string();
        let migrated = migrate_config_text(&doc, FixTier::User).unwrap();
        assert!(migrated.changed);
        let value: Value =
            serde_json::from_str(&crate::jsonc::strip_jsonc(&migrated.text)).unwrap();
        assert_eq!(value["lsp"]["idle_minutes"], expected);
        assert_eq!(value["idle"], json!({"root_ttl_minutes":20}));
        assert_eq!(value["inspect"], json!({"enabled":false}));
        assert_eq!(value["harnesses"]["pi"]["lsp"]["idle_minutes"], expected);
        assert!(
            !migrate_config_text(&migrated.text, FixTier::User)
                .unwrap()
                .changed
        );
    }
    let migrated = migrate_config_text(
        r#"{"idle":{"lsp_ttl_minutes":10},"lsp":{"idle_minutes":"never"}}"#,
        FixTier::User,
    )
    .unwrap();
    let value: Value = serde_json::from_str(&migrated.text).unwrap();
    assert_eq!(
        value["lsp"],
        json!({"idle_shutdown": false}),
        "the old canonical `never` beats the older TTL alias"
    );
    // A whole number written as a float migrates as that number, matching
    // the load-time translation in both languages.
    let migrated =
        migrate_config_text(r#"{"idle":{"lsp_ttl_minutes":12.0}}"#, FixTier::User).unwrap();
    let value: Value = serde_json::from_str(&migrated.text).unwrap();
    assert_eq!(value["lsp"]["idle_minutes"], 12);
}

#[test]
fn doctor_fix_removes_retired_hang_threshold() {
    let doc = "{\n  // bridge tuning\n  \"bridge\": {\n    \"request_timeout_ms\": 45000,\n    \"hang_threshold\": 3\n  },\n  \"harnesses\": {\"pi\": {\"bridge\": {\"hang_threshold\": 5}, \"edit_mode\": \"hashline\"}}\n}\n";
    for tier in [FixTier::User, FixTier::Project] {
        let migration = assert_fix_preserves_intent(doc, tier);
        assert!(
            migration.text.contains("// bridge tuning"),
            "{}",
            migration.text
        );
        let value: Value =
            serde_json::from_str(&crate::jsonc::strip_jsonc(&migration.text)).unwrap();
        assert_eq!(value["bridge"], json!({"request_timeout_ms": 45000}));
        // The emptied harness bridge block goes with its only key.
        assert_eq!(value["harnesses"]["pi"], json!({"edit_mode": "hashline"}));
        assert!(!migrate_config_text(&migration.text, tier).unwrap().changed);
    }
    let migration =
        migrate_config_text(r#"{"bridge":{"hang_threshold":2}}"#, FixTier::User).unwrap();
    assert!(migration.changed);
    assert_eq!(
        serde_json::from_str::<Value>(&migration.text).unwrap(),
        json!({})
    );
}

/// The resolved values a document stands for. The retired names it uses are
/// first translated the way `doctor --fix` reads them: ordinary loading
/// refuses the names retired in 0.62 or earlier, so the translation is the
/// meaning a fix must keep.
fn resolved(doc: &str, tier: &str, harness: Option<&Harness>) -> Value {
    let mut translated: Map<String, Value> =
        serde_json::from_str(&crate::jsonc::strip_jsonc(doc)).unwrap();
    let document_tier = if tier == "user" {
        feature_config::DocumentTier::User
    } else {
        feature_config::DocumentTier::Project
    };
    feature_config::translate_document(&mut translated, document_tier);
    let doc = Value::Object(translated).to_string();
    let mut tiers = Vec::new();
    if tier == "project" {
        tiers.push(ConfigTier {
            tier: "user".to_string(),
            source: "user".to_string(),
            doc: "{}".to_string(),
        });
    }
    tiers.push(ConfigTier {
        tier: tier.to_string(),
        source: tier.to_string(),
        doc: doc.to_string(),
    });
    let result = resolve_config_for_harness(&tiers, harness);
    assert!(result.errors.is_empty(), "{doc}: {:?}", result.errors);
    let config = result.config;
    json!({
        "disabled_tools": config.disabled_tools,
        "indexes": serde_json::to_value(config.indexes).unwrap(),
        "github": serde_json::to_value(&config.github).unwrap(),
        "backup": config.backup.enabled,
        "bash": config.bash.enabled,
        "bash_features": [config.experimental_bash_rewrite, config.experimental_bash_compress, config.experimental_bash_background],
        "lsp_ty": config.experimental_lsp_ty,
    })
}

/// Fixing a file must preserve the values ordinary loading derives from its
/// retired keys, and the fixed file must use none of them any more.
fn assert_fix_preserves_intent(doc: &str, tier: FixTier) -> Migration {
    let tier_name = if tier == FixTier::User {
        "user"
    } else {
        "project"
    };
    let migration = migrate_config_text(doc, tier).unwrap();
    assert!(migration.changed, "{doc} needed migration");
    for harness in [None, Some(Harness::Opencode), Some(Harness::Pi)] {
        let before = resolved(doc, tier_name, harness.as_ref());
        let after = resolved(&migration.text, tier_name, harness.as_ref());
        assert_eq!(before, after, "{doc}\n=>\n{}", migration.text);
    }
    let value: Value = serde_json::from_str(&crate::jsonc::strip_jsonc(&migration.text)).unwrap();
    let mut fixed = value.as_object().unwrap().clone();
    let document_tier = if tier == FixTier::User {
        feature_config::DocumentTier::User
    } else {
        feature_config::DocumentTier::Project
    };
    let check = feature_config::translate_document(&mut fixed, document_tier);
    assert!(!check.legacy_input, "{:?}", check.retired_keys);
    migration
}

#[test]
fn legacy_registration_and_index_keys_become_canonical() {
    for doc in [
        r#"{"tool_surface": "recommended"}"#,
        r#"{"tool_surface": "all"}"#,
        r#"{"tool_surface": "minimal", "disabled_tools": []}"#,
        r#"{"hoist_builtin_tools": false}"#,
        r#"{"hoist_builtin_tools": false, "bash": false, "backup": {"enabled": false}}"#,
        r#"{"enabled": false}"#,
        r#"{"disabled_tools": ["aft_glob", "aft_bash", "aft_zoom"]}"#,
        r#"{"search_index": false, "experimental_semantic_search": false, "callgraph_store": true}"#,
        r#"{"semantic_search": true, "experimental_semantic_search": false, "indexes": {"trigram": false}}"#,
        r#"{"github": {"enabled": false, "write": true}}"#,
        r#"{"github": {"enabled": true}}"#,
        r#"{"harnesses": {"pi": {"tool_surface": "minimal", "search_index": false}, "opencode": {"disabled_tools": ["aft_read"]}}}"#,
    ] {
        let migration = assert_fix_preserves_intent(doc, FixTier::User);
        for (retired, _) in RETIRED_PATHS {
            let value: Value = serde_json::from_str(&migration.text).unwrap();
            let pointer = format!("/{}", retired.replace('.', "/"));
            assert!(
                value.pointer(&pointer).is_none(),
                "{retired} left in {}",
                migration.text
            );
        }
    }
}

#[test]
fn an_empty_generated_base_list_is_persisted() {
    let migration = assert_fix_preserves_intent(r#"{"tool_surface": "all"}"#, FixTier::User);
    let value: Value = serde_json::from_str(&migration.text).unwrap();
    assert_eq!(value, json!({"disabled_tools": []}));
}

#[test]
fn comments_and_unrelated_keys_survive_a_fix() {
    let doc = "{\n  // pick the fast path\n  \"edit_mode\": \"hashline\",\n  /* old */\n  \"search_index\": false,\n  \"harnesses\": {\n    // pi only\n    \"pi\": {\"hoist_builtin_tools\": false}\n  }\n}\n";
    let migration = assert_fix_preserves_intent(doc, FixTier::User);
    for kept in [
        "// pick the fast path",
        "/* old */",
        "// pi only",
        "\"edit_mode\": \"hashline\"",
    ] {
        assert!(
            migration.text.contains(kept),
            "{kept} missing from {}",
            migration.text
        );
    }
}

#[test]
fn files_without_legacy_input_are_left_byte_identical() {
    for doc in [
        "{\n  // nothing to do\n  \"disabled_tools\": [\"aft_zoom\"],\n  \"indexes\": {\"semantic\": false}\n}\n",
        "{}",
        r#"{"gh_shim": {"binary_path": "/opt/aft"}}"#,
        // A false runtime gate is a current key that only switches its
        // behaviour off, so there is no registration choice to record.
        r#"{"backup": {"enabled": false}}"#,
        r#"{"bash": {"enabled": false}, "inspect": {"enabled": false}}"#,
    ] {
        let migration = migrate_config_text(doc, FixTier::User).unwrap();
        assert!(!migration.changed, "{doc}");
        assert_eq!(migration.text, doc);
    }
}

#[test]
fn retired_github_aliases_are_repaired() {
    let migration = migrate_config_text(
        r#"{"gh_read": {"enabled": true}, "gh_shim": {"enabled": false, "binary_path": "/opt/aft"}}"#,
        FixTier::User,
    )
    .unwrap();
    let value: Value = serde_json::from_str(&migration.text).unwrap();
    assert_eq!(
        value,
        json!({"gh_shim": {"binary_path": "/opt/aft"}, "github": {"read": true, "shim": false}})
    );
    let after = resolved(&migration.text, "user", None);
    assert_eq!(
        after["github"],
        json!({"shim": false, "read": true, "write": false})
    );

    // Canonical leaves win over the aliases; conflicts are reported.
    let migration = migrate_config_text(
        r#"{"github": {"read": false}, "gh_read": {"enabled": true}, "gh_shim": {"enabled": true}}"#,
        FixTier::User,
    )
    .unwrap();
    let value: Value = serde_json::from_str(&migration.text).unwrap();
    assert_eq!(value, json!({"github": {"read": false, "shim": true}}));
    assert!(migration
        .notes
        .iter()
        .any(|note| note.contains("gh_read.enabled=true ignored")));

    // The master switch's generated value outranks the older alias.
    let migration = migrate_config_text(
        r#"{"github": {"enabled": false}, "gh_shim": {"enabled": true}}"#,
        FixTier::User,
    )
    .unwrap();
    let value: Value = serde_json::from_str(&migration.text).unwrap();
    assert_eq!(
        value,
        json!({"github": {"read": false, "write": false, "shim": false}})
    );
    assert!(migration
        .notes
        .iter()
        .any(|note| note.contains("gh_shim.enabled=true ignored")));
}

#[test]
fn project_fixes_never_materialize_protected_disables() {
    let migration = assert_fix_preserves_intent(r#"{"enabled": false}"#, FixTier::Project);
    let value: Value = serde_json::from_str(&migration.text).unwrap();
    let list: Vec<&str> = value["disabled_tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    for protected in feature_config::HOST_TOOL_NAMES
        .iter()
        .chain(["aft_safety"].iter())
    {
        assert!(!list.contains(protected), "{protected}");
        assert!(migration
            .notes
            .iter()
            .any(|note| note.contains(&format!("disable {protected};"))));
    }
    assert!(list.contains(&"aft_zoom"));

    let migration =
        assert_fix_preserves_intent(r#"{"hoist_builtin_tools": false}"#, FixTier::Project);
    let value: Value = serde_json::from_str(&migration.text).unwrap();
    assert_eq!(value, json!({"disabled_tools": []}));
}

/// The move/delete default belongs to the user base: fixing a project file
/// writes only the names its own legacy keys imply, so a user who enabled
/// move and delete keeps them.
#[test]
fn project_fixes_never_materialize_the_default_disables() {
    for (doc, want) in [
        (r#"{"hoist_builtin_tools": false}"#, json!([])),
        (
            r#"{"hoist_builtin_tools": false, "bash": false}"#,
            json!([]),
        ),
        // A false gate beside a retired key still records no disable.
        (
            r#"{"search_index": false, "inspect": {"enabled": false}}"#,
            Value::Null,
        ),
    ] {
        let migration = migrate_config_text(doc, FixTier::Project).unwrap();
        let value: Value = serde_json::from_str(&migration.text).unwrap();
        assert_eq!(value["disabled_tools"], want, "{doc}");
        // The original file names retired keys that loading refuses; the
        // rewritten file is the one that loads.
        for text in [migration.text.as_str()] {
            let tiers = [
                ConfigTier {
                    tier: "user".to_string(),
                    source: "user".to_string(),
                    doc: r#"{"disabled_tools": []}"#.to_string(),
                },
                ConfigTier {
                    tier: "project".to_string(),
                    source: "project".to_string(),
                    doc: text.to_string(),
                },
            ];
            let result = resolve_config_for_harness(&tiers, None);
            assert!(result.errors.is_empty());
            for kept in ["aft_move", "aft_delete"] {
                assert!(
                    !result.config.disabled_tools.iter().any(|name| name == kept),
                    "{text}: {kept} must stay registered"
                );
            }
        }
    }
}

#[test]
fn a_multi_file_run_keeps_successful_repairs_when_another_file_fails() {
    let dir = tempfile::tempdir().unwrap();
    let good = dir.path().join("user.jsonc");
    let bad = dir.path().join("project.jsonc");
    std::fs::write(&good, r#"{"search_index": false}"#).unwrap();
    std::fs::write(&bad, r#"{"search_index": false"#).unwrap();
    let outcomes = fix_files(&[
        (good.clone(), FixTier::User),
        (bad.clone(), FixTier::Project),
    ]);
    assert_eq!(outcomes[0].status, "rewritten");
    assert_eq!(outcomes[1].status, "failed");
    let fixed: Value = serde_json::from_str(&std::fs::read_to_string(&good).unwrap()).unwrap();
    assert_eq!(fixed, json!({"indexes": {"trigram": false}}));
    assert_eq!(
        std::fs::read_to_string(&bad).unwrap(),
        r#"{"search_index": false"#
    );
}

#[test]
fn explicit_fix_repairs_legacy_project_file_in_place_without_relocating() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(".pi/aft.jsonc");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(
        &path,
        "{\n // committed settings\n \"experimental_bash_compress\": false\n}\n",
    )
    .unwrap();
    let targets = fix_targets(None, dir.path());
    assert_eq!(targets, vec![(path.clone(), FixTier::Project)]);
    let outcomes = fix_files(&targets);
    assert_eq!(outcomes[0].status, "rewritten");
    assert!(outcomes[0].error.is_none());
    assert!(std::fs::read_to_string(&path)
        .unwrap()
        .contains("// committed settings"));
    assert!(!dir.path().join(".cortexkit/aft.jsonc").exists());
}

#[test]
fn without_a_project_file_only_the_user_file_is_a_target() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("aft.jsonc");
    std::fs::write(&user, "{}").unwrap();
    let cwd = dir.path().join("elsewhere");
    std::fs::create_dir_all(&cwd).unwrap();
    assert_eq!(
        fix_targets(Some(&user), &cwd),
        vec![(user.clone(), FixTier::User)]
    );
    std::fs::create_dir_all(cwd.join(".cortexkit")).unwrap();
    std::fs::write(cwd.join(".cortexkit/aft.jsonc"), "{}").unwrap();
    assert_eq!(fix_targets(None, &cwd).len(), 1);
    assert_eq!(fix_targets(None, &cwd)[0].1, FixTier::Project);
}

#[test]
fn experimental_keys_doctor_preserves_opt_in_defaults_and_precedence() {
    for tier in [FixTier::User, FixTier::Project] {
        for (input, expected) in [
            (
                json!({"experimental_lsp_ty": true}),
                json!({"experimental": {"lsp_ty": true}}),
            ),
            (
                json!({"experimental_bash_rewrite": true}),
                json!({"bash": {"rewrite": true, "compress": false, "background": false}}),
            ),
            (
                json!({"experimental_bash_compress": true}),
                json!({"bash": {"rewrite": false, "compress": true, "background": false}}),
            ),
            (
                json!({"experimental_bash_background": true}),
                json!({"bash": {"rewrite": false, "compress": false, "background": true}}),
            ),
            (
                json!({"experimental_bash_rewrite": true, "experimental": {"bash": {"rewrite": false, "compress": true}}}),
                json!({"bash": {"rewrite": false, "compress": true, "background": false}}),
            ),
            (
                json!({"experimental_bash_rewrite": true, "bash": {"compress": true}}),
                json!({"bash": {"compress": true}}),
            ),
            (
                json!({"experimental_lsp_ty": true, "experimental": {"lsp_ty": false}}),
                json!({"experimental": {"lsp_ty": false}}),
            ),
            (
                json!({"experimental": {"bash": {"rewrite": true, "long_running_reminder_enabled": false, "long_running_reminder_interval_ms": 1000}}}),
                json!({"bash": {"rewrite": true, "compress": false, "background": false, "long_running_reminder_enabled": false, "long_running_reminder_interval_ms": 1000}}),
            ),
            (json!({"experimental": {"bash": true}}), json!({})),
            (
                json!({"harnesses": {"pi": {"experimental_bash_background": true}, "opencode": {"experimental_lsp_ty": true}}}),
                json!({"harnesses": {"pi": {"bash": {"rewrite": false, "compress": false, "background": true}}, "opencode": {"experimental": {"lsp_ty": true}}}}),
            ),
        ] {
            let migration = assert_fix_preserves_intent(&input.to_string(), tier);
            let value: Value = serde_json::from_str(&migration.text).unwrap();
            assert_eq!(value, expected, "{input}");
            assert!(!migrate_config_text(&migration.text, tier).unwrap().changed);
        }
        let tuning_only = r#"{"experimental":{"bash":{"long_running_reminder_enabled":false}}}"#;
        // A block with only reminder settings moves to top-level `bash`
        // without feature flags, so they keep their defaults.
        let migration = assert_fix_preserves_intent(tuning_only, tier);
        assert_eq!(
            serde_json::from_str::<Value>(&migration.text).unwrap(),
            json!({"bash": {"long_running_reminder_enabled": false}})
        );
    }
}

#[test]
fn experimental_keys_auto_migrate_user_once_via_doctor_mapping() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    let input = "{\n  // keep the opt-in settings\n  \"experimental_lsp_ty\": true,\n  \"experimental_bash_rewrite\": true,\n  \"experimental_bash_compress\": false,\n  \"experimental_bash_background\": true,\n  \"harnesses\": {\"pi\": {\"experimental_bash_background\": false}}\n}\n";
    std::fs::write(&path, input).unwrap();
    let outcome = auto_migrate_user_config(&path).expect("experimental keys need migration");
    let UserConfigMigration::Migrated { backup, notice, .. } = outcome else {
        panic!("expected a rewrite, got {outcome:?}");
    };
    assert_eq!(std::fs::read_to_string(&backup).unwrap(), input);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("// keep the opt-in settings"));
    let value: Value = serde_json::from_str(&crate::jsonc::strip_jsonc(&text)).unwrap();
    assert_eq!(
        value["bash"],
        json!({"rewrite": true, "compress": false, "background": true})
    );
    assert_eq!(value["experimental"], json!({"lsp_ty": true}));
    assert_eq!(
        value["harnesses"]["pi"]["bash"],
        json!({"rewrite": false, "compress": false, "background": false})
    );
    assert!(!value
        .as_object()
        .unwrap()
        .contains_key("experimental_lsp_ty"));
    assert_eq!(
        text,
        migrate_config_text(input, FixTier::User).unwrap().text
    );
    assert!(notice.contains("experimental_lsp_ty"));
    assert!(notice.contains("experimental_bash_rewrite"));
    assert_eq!(auto_migrate_user_config(&path), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(backups(dir.path()).len(), 1);
}

const RETIRED_USER_FILE: &str =
    "{\n  // my settings\n  \"search_index\": false,\n  \"hoist_builtin_tools\": false\n}\n";

/// A user file whose only retired key is translated in memory at 0.64, so a
/// failed rewrite is reported with a notice rather than refused.
const TRANSLATED_USER_FILE: &str =
    "{\n  // my settings\n  \"views\": {\"idle_checkout_hours\": 72}\n}\n";

fn auto_migrate_user_config(path: &Path) -> Option<UserConfigMigration> {
    with_backup_dir_for_test(path.parent().unwrap(), || {
        super::auto_migrate_user_config(path)
    })
}

fn auto_migrate_user_config_with_writer(
    path: &Path,
    write: impl FnOnce(&Path, &str, Permissions, bool) -> io::Result<()>,
) -> Option<UserConfigMigration> {
    auto_migrate_user_config_with_reader(
        path,
        path,
        || path.parent().unwrap().to_path_buf(),
        write,
        |path| fs::read_to_string(path),
        |_| unreachable!("in-place writes do not remove a legacy path"),
    )
}

#[test]
fn failed_user_config_migration_at_0_65_leaves_idle_key_for_refusal() {
    let _release = feature_config::override_running_release_for_test((0, 65));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, TRANSLATED_USER_FILE).unwrap();

    let attempted = std::cell::Cell::new(false);
    assert_eq!(
        auto_migrate_user_config_with_writer(&path, |_, _, _, _| {
            attempted.set(true);
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "rename denied",
            ))
        }),
        None
    );
    assert!(attempted.get(), "the failed rewrite must reach the writer");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        TRANSLATED_USER_FILE
    );
    assert!(backups(dir.path()).is_empty());
    let result = resolve_config_for_harness(
        &[ConfigTier {
            tier: "user".to_string(),
            source: path.display().to_string(),
            doc: TRANSLATED_USER_FILE.to_string(),
        }],
        None,
    );
    assert_eq!(
        result.errors,
        ["removed_config_key:views.idle_checkout_hours; run npx @cortexkit/aft doctor --fix"]
    );
}

#[test]
fn config_migration_directory_sync_error_is_before_commit() {
    let _release = feature_config::override_running_release_for_test((0, 64));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, TRANSLATED_USER_FILE).unwrap();
    let outcome =
        auto_migrate_user_config_with_writer(&path, |target, contents, permissions, relocating| {
            crate::durability::FAIL_DIRECTORY_SYNC
                .with(|slot| slot.replace(Some(target.parent().unwrap().to_path_buf())));
            publish_conversion(target, contents, permissions, relocating)
        })
        .expect("reported failure");

    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        TRANSLATED_USER_FILE
    );
    assert!(backups(dir.path()).is_empty());
    let UserConfigMigration::NotMigrated { reason, .. } = outcome else {
        panic!("a failed sync must leave the settings unchanged: {outcome:?}");
    };
    assert!(
        reason.contains("injected directory sync failure"),
        "{reason}"
    );
}

#[test]
fn config_migration_post_rename_sync_error_keeps_backup() {
    let _release = feature_config::override_running_release_for_test((0, 64));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    fs::write(&path, TRANSLATED_USER_FILE).unwrap();
    let outcome =
        auto_migrate_user_config_with_writer(&path, |target, contents, permissions, relocating| {
            publish_conversion(target, contents, permissions, relocating)?;
            crate::durability::FAIL_DIRECTORY_SYNC
                .with(|slot| slot.replace(Some(target.parent().unwrap().to_path_buf())));
            Ok(())
        })
        .expect("reported failure");

    let UserConfigMigration::NotMigrated { reason, .. } = outcome else {
        panic!("an unsynced replacement must not be reported as migrated: {outcome:?}");
    };
    assert!(
        reason.contains("injected directory sync failure"),
        "{reason}"
    );
    let converted = fs::read_to_string(&path).unwrap();
    assert_eq!(
        parse_document(&converted).unwrap(),
        json!({"idle": {"checkout_hours": 72}})
    );
    let copies = backups(dir.path());
    assert_eq!(copies.len(), 1);
    assert_eq!(
        fs::read_to_string(&copies[0]).unwrap(),
        TRANSLATED_USER_FILE
    );
}

#[test]
fn settings_editor_error_discards_successful_prior_edits_without_an_old_copy() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("aft.jsonc");
    let data = dir.path().join("data");
    let original = "{\n  // user settings\n  \"bash\": {\"runon_enabled\": false},\n  \"remote_exec\": false\n}\n";
    fs::write(&file, original).unwrap();

    // Removing bash.runon_enabled is valid, but the next edit cannot set a
    // member of remote_exec because the existing value isn't an object.
    let error = migrate_user_config_text(original).unwrap_err();
    assert!(
        error.contains("set_member at /remote_exec/enabled"),
        "{error}"
    );
    with_backup_dir_for_test(&data, || super::auto_migrate_user_config(&file));
    assert_eq!(fs::read(&file).unwrap(), original.as_bytes());
    assert!(!data.exists(), "an editor error must not attempt a backup");
    assert_eq!(
        fs::read_dir(dir.path())
            .unwrap()
            .filter(|entry| entry.as_ref().unwrap().file_name() != ".aft.jsonc.migrate.lock")
            .count(),
        1,
        "an editor error must not leave any other files"
    );
}

#[test]
fn settings_conversion_keeps_comments_order_and_private_old_copy() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("aft.jsonc");
    let data = dir.path().join("data");
    let original = concat!(
        "{\r\n",
        "  // leave the keys in this order\r\n",
        "  \"storage\": {\r\n",
        "    // custom storage\r\n",
        "    \"cache_dir\": \"~/aft-cache\", // keep this cache comment\r\n",
        "  },\r\n",
        "  \"bash\": true, // keep this shell comment\r\n",
        "  \"format_on_edit\": false,\r\n",
        "}\r\n",
    );
    fs::write(&file, original).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        fs::set_permissions(&file, Permissions::from_mode(0o640)).unwrap();
    }
    let start = || with_backup_dir_for_test(&data, || super::auto_migrate_user_config(&file));
    let Some(UserConfigMigration::Migrated { backup, .. }) = start() else {
        panic!("both old settings must migrate");
    };
    assert_eq!(backup.parent(), Some(data.as_path()));
    assert_eq!(fs::read(&backup).unwrap(), original.as_bytes());
    assert!(backups(dir.path()).is_empty());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&backup), 0o600);
        assert_eq!(mode(&file), 0o640);
    }

    let converted = fs::read_to_string(&file).unwrap();
    let value = parse_document(&converted).unwrap();
    assert_eq!(
        value["storage"]["cache_dir"],
        serde_json::json!({"kind":"dir", "path":"~/aft-cache"})
    );
    assert_eq!(value["bash"]["enabled"], true);
    let mut last = 0;
    for part in [
        "// leave the keys in this order\r\n",
        "\"storage\"",
        "// custom storage\r\n",
        "\"cache_dir\"",
        "// keep this cache comment\r\n",
        "\"bash\"",
        "// keep this shell comment\r\n",
        "\"format_on_edit\"",
    ] {
        let next = converted
            .find(part)
            .unwrap_or_else(|| panic!("{part:?} missing: {converted}"));
        assert!(next > last, "{part:?} out of order: {converted}");
        last = next;
    }
    let modified = fs::metadata(&file).unwrap().modified().unwrap();
    assert_eq!(start(), None);
    assert_eq!(fs::read_to_string(&file).unwrap(), converted);
    assert_eq!(fs::metadata(&file).unwrap().modified().unwrap(), modified);
    assert_eq!(backups(&data), [backup]);
}

#[test]
fn migration_pre_rename_error_preserves_original_and_removes_backup() {
    let _release = feature_config::override_running_release_for_test((0, 64));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, TRANSLATED_USER_FILE).unwrap();
    let outcome = auto_migrate_user_config_with_writer(&path, |_, _, _, _| {
        Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "rename denied",
        ))
    })
    .expect("reported failure");
    assert!(matches!(outcome, UserConfigMigration::NotMigrated { .. }));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        TRANSLATED_USER_FILE
    );
    assert!(backups(dir.path()).is_empty());
}

fn backups(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .filter(|path| path.to_string_lossy().contains(".bak-"))
        .collect();
    found.sort();
    found
}

/// The user file is rewritten with the doctor migration, keeps its comment,
/// leaves the old text in a backup, and a second load changes nothing.
#[test]
fn auto_migration_rewrites_the_user_file_once_and_keeps_a_backup() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, RETIRED_USER_FILE).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let outcome = auto_migrate_user_config(&path).expect("migrated");
    let UserConfigMigration::Migrated { backup, notice, .. } = &outcome else {
        panic!("expected a rewrite, got {outcome:?}");
    };
    let text = std::fs::read_to_string(&path).unwrap();
    assert_eq!(
        text,
        migrate_config_text(RETIRED_USER_FILE, FixTier::User)
            .unwrap()
            .text
    );
    assert!(text.contains("// my settings"), "{text}");
    assert!(retired_key_translation(&text).is_none(), "{text}");
    assert_eq!(std::fs::read_to_string(backup).unwrap(), RETIRED_USER_FILE);
    // macOS's temp dir is a symlink (/var -> /private/var).
    let canonical = |paths: Vec<std::path::PathBuf>| -> Vec<std::path::PathBuf> {
        paths
            .into_iter()
            .map(|path| std::fs::canonicalize(path).unwrap())
            .collect()
    };
    assert_eq!(
        canonical(backups(dir.path())),
        canonical(vec![backup.clone()])
    );
    assert!(
        notice.contains("hoist_builtin_tools, search_index"),
        "{notice}"
    );
    assert!(notice.contains(&backup.display().to_string()), "{notice}");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "the rewrite keeps the file mode");
    }

    assert_eq!(
        auto_migrate_user_config(&path),
        None,
        "second run is a no-op"
    );
    assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    assert_eq!(backups(dir.path()).len(), 1);
    let lock_file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.path().join(".aft.jsonc.migrate.lock"))
        .unwrap();
    lock_file
        .try_lock()
        .expect("the migration releases its lock");
}

/// Several loaders migrating at once converge on one rewrite, one backup and
/// one notice.
#[test]
fn concurrent_auto_migrations_converge() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, RETIRED_USER_FILE).unwrap();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
    let handles: Vec<_> = (0..8)
        .map(|_| {
            let path = path.clone();
            let barrier = barrier.clone();
            std::thread::spawn(move || {
                barrier.wait();
                auto_migrate_user_config(&path)
            })
        })
        .collect();
    let outcomes: Vec<_> = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect();
    let migrated = outcomes
        .iter()
        .filter(|outcome| matches!(outcome, Some(UserConfigMigration::Migrated { .. })))
        .count();
    assert_eq!(migrated, 1, "{outcomes:?}");
    assert!(
        outcomes
            .iter()
            .all(|outcome| !matches!(outcome, Some(UserConfigMigration::NotMigrated { .. }))),
        "{outcomes:?}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        migrate_config_text(RETIRED_USER_FILE, FixTier::User)
            .unwrap()
            .text
    );
    assert_eq!(backups(dir.path()).len(), 1);
}

/// A read-only user file is never rewritten; the caller translates it in
/// memory and the notice says why the file was left alone. When the file
/// names a key retired in 0.62 or earlier, loading refuses it instead, and
/// that refusal is the only message.
#[test]
fn a_read_only_user_file_is_left_alone_with_a_notice() {
    let _release = feature_config::override_running_release_for_test((0, 64));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, TRANSLATED_USER_FILE).unwrap();
    let set_readonly = |readonly: bool| {
        let mut permissions = std::fs::metadata(&path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(readonly);
        std::fs::set_permissions(&path, permissions).unwrap();
    };
    set_readonly(true);

    let outcome = auto_migrate_user_config(&path).expect("reported");
    let UserConfigMigration::NotMigrated { reason, notice, .. } = &outcome else {
        panic!("expected no rewrite, got {outcome:?}");
    };
    assert_eq!(reason, "the file is read-only");
    assert!(
        notice.contains("applied their current equivalents"),
        "{notice}"
    );
    assert!(notice.contains("doctor --fix"), "{notice}");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        TRANSLATED_USER_FILE
    );
    assert!(backups(dir.path()).is_empty());

    // Loading the same text still resolves, translated in memory.
    let load = |doc: &str| {
        resolve_config_for_harness(
            &[ConfigTier {
                tier: "user".to_string(),
                source: path.display().to_string(),
                doc: doc.to_string(),
            }],
            None,
        )
    };
    let result = load(TRANSLATED_USER_FILE);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.config.idle.checkout_hours, 72);

    set_readonly(false);
    std::fs::write(&path, RETIRED_USER_FILE).unwrap();
    set_readonly(true);
    assert_eq!(auto_migrate_user_config(&path), None);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), RETIRED_USER_FILE);
    assert_eq!(
        load(RETIRED_USER_FILE).errors,
        [
            "removed_config_key:hoist_builtin_tools; run npx @cortexkit/aft doctor --fix",
            "removed_config_key:search_index; run npx @cortexkit/aft doctor --fix",
        ]
    );
    set_readonly(false);
}

#[test]
fn auto_migration_ignores_current_missing_and_unparsable_files() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    assert_eq!(auto_migrate_user_config(&path), None);
    for text in [
        "{\n  \"indexes\": {\"semantic\": false},\n  \"bash\": {\"enabled\": false}\n}\n",
        "{ \"search_index\": false",
    ] {
        std::fs::write(&path, text).unwrap();
        assert_eq!(auto_migrate_user_config(&path), None, "{text}");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
    }
    assert!(backups(dir.path()).is_empty());
}

#[test]
fn a_held_lock_defers_but_a_leftover_lock_file_does_not_block() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    fs::write(&path, RETIRED_USER_FILE).unwrap();
    let lock = dir.path().join(".aft.jsonc.migrate.lock");
    let legacy_contents = "1234-5678-0";
    fs::write(&lock, legacy_contents).unwrap();
    let holder = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock)
        .unwrap();
    holder.try_lock().unwrap();

    let (attempt_tx, attempt_rx) = std::sync::mpsc::channel();
    std::thread::spawn({
        let path = path.clone();
        move || {
            let start = Instant::now();
            let outcome = auto_migrate_user_config(&path);
            let _ = attempt_tx.send((outcome, start.elapsed()));
        }
    });
    let (outcome, elapsed) = attempt_rx
        .recv_timeout(MIGRATION_LOCK_WAIT + Duration::from_secs(10))
        .unwrap();
    assert!(elapsed >= MIGRATION_LOCK_WAIT);
    assert_eq!(outcome, None);
    assert_eq!(fs::read_to_string(&path).unwrap(), RETIRED_USER_FILE);

    // Closing the handle leaves the file behind, just as exiting would.
    // Even recent contents written by an older version do not hold the lock.
    drop(holder);
    assert!(matches!(
        auto_migrate_user_config(&path),
        Some(UserConfigMigration::Migrated { .. })
    ));
    assert_eq!(fs::read_to_string(&lock).unwrap(), legacy_contents);
}

/// A symlinked user file (for example from a dotfiles checkout) is rewritten
/// at its target, so the link itself survives.
#[cfg(unix)]
#[test]
fn a_symlinked_user_file_is_rewritten_at_its_target() {
    let dir = tempfile::tempdir().unwrap();
    let real = dir.path().join("dotfiles-aft.jsonc");
    std::fs::write(&real, RETIRED_USER_FILE).unwrap();
    let link_dir = dir.path().join("config");
    std::fs::create_dir_all(&link_dir).unwrap();
    let link = link_dir.join("aft.jsonc");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    assert!(matches!(
        auto_migrate_user_config(&link),
        Some(UserConfigMigration::Migrated { .. })
    ));
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(retired_key_translation(&std::fs::read_to_string(&real).unwrap()).is_none());
}

/// A debug build (a test run, or the `target/debug/aft` a test spawns) that
/// inherited the operator's real HOME must not rewrite the operator's own
/// config file: it translates in memory and says why. The account's config
/// directory comes from the storage fence's test seam, so this test never
/// looks at the real one. `AFT_ALLOW_PRODUCTION_MIGRATION=1` opts back in.
#[cfg(debug_assertions)]
#[test]
fn a_debug_build_never_rewrites_a_user_file_in_the_account_config_dir() {
    let _release = feature_config::override_running_release_for_test((0, 64));
    let fixture = tempfile::tempdir().unwrap();
    let config_dir = fixture.path().join("account/.config/cortexkit");
    std::fs::create_dir_all(&config_dir).unwrap();
    let path = config_dir.join("aft.jsonc");
    std::fs::write(&path, TRANSLATED_USER_FILE).unwrap();
    let modified = std::fs::metadata(&path).unwrap().modified().unwrap();

    let outcome = crate::production_storage::with_test_account(&config_dir, false, || {
        auto_migrate_user_config(&path)
    })
    .expect("reported");
    let UserConfigMigration::NotMigrated { reason, notice, .. } = &outcome else {
        panic!("expected no rewrite, got {outcome:?}");
    };
    assert!(reason.contains(crate::production_storage::CODE), "{reason}");
    assert!(
        reason.contains("AFT_ALLOW_PRODUCTION_MIGRATION=1"),
        "{reason}"
    );
    assert!(
        notice.contains("applied their current equivalents"),
        "{notice}"
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        TRANSLATED_USER_FILE
    );
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        modified
    );
    assert_eq!(
        std::fs::read_dir(&config_dir).unwrap().count(),
        1,
        "no backup, lock or temporary file may be created"
    );

    let opted_in = crate::production_storage::with_test_account(&config_dir, true, || {
        auto_migrate_user_config(&path)
    });
    assert!(
        matches!(opted_in, Some(UserConfigMigration::Migrated { .. })),
        "{opted_in:?}"
    );
}

#[test]
fn doctor_fix_removes_opencode_prompt_transport_keys() {
    for tier in [FixTier::User, FixTier::Project] {
        let input = r#"{
          // Keep unrelated configuration and comments.
          "opencode": {"server_url":"http://127.0.0.1:4096","server_password_env":"PW"},
          "harnesses": {"opencode": {"opencode": {"server_url":"http://host"}}},
          "format_on_edit": false
        }"#;
        let migrated = migrate_config_text(input, tier).unwrap();
        assert!(migrated.changed);
        assert!(!migrated.text.contains("server_url"));
        assert!(!migrated.text.contains("server_password_env"));
        assert!(migrated.text.contains("Keep unrelated"));
        assert!(migrated.text.contains("format_on_edit"));
        assert!(!migrate_config_text(&migrated.text, tier).unwrap().changed);

        let tier_name = if tier == FixTier::User {
            "user"
        } else {
            "project"
        };
        let mut tiers = Vec::new();
        if tier == FixTier::Project {
            tiers.push(ConfigTier {
                tier: "user".to_string(),
                source: "user".to_string(),
                doc: "{}".to_string(),
            });
        }
        tiers.push(ConfigTier {
            tier: tier_name.to_string(),
            source: tier_name.to_string(),
            doc: migrated.text.clone(),
        });
        let loaded = resolve_config_for_harness(&tiers, Some(&Harness::Opencode));
        assert!(
            loaded.errors.is_empty(),
            "fixed file did not load: {:?}",
            loaded.errors
        );
    }
}

const DATA_LAYER_FILE: &str = "{\n  // index settings\n  \"views\": {\"enabled\": true, \"callgraph_copies\": 2, \"idle_checkout_hours\": 9000},\n  \"worktree\": {\"ram_overlay\": false},\n  \"idle\": {\"root_ttl_minutes\": 20},\n  \"harnesses\": {\"pi\": {\"views\": {\"idle_checkout_hours\": 12, \"enabled\": false}, \"edit_mode\": \"hashline\"}}\n}\n";

#[test]
fn retired_runon_user_rewrite_preserves_comments_harnesses_and_backup() {
    let input = r#"{
  // remote preference
  "remote_exec": {"enabled": true, "default_demand": "linux"},
  "bash": {"runon_enabled": false, "enabled": true},
  "harnesses": {
    // pi preference
    "pi": {"remote_exec": {"enabled": true}, "bash": {"runon_enabled": true}},
    "opencode": {"remote_exec": {"enabled": true}, "bash": {"runon_enabled": false}}
  }
}"#;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, input).unwrap();
    let outcome = auto_migrate_user_config(&path).unwrap();
    let UserConfigMigration::Migrated { notice, backup, .. } = outcome else {
        panic!("expected user migration");
    };
    assert_eq!(std::fs::read_to_string(backup).unwrap(), input);
    let text = std::fs::read_to_string(&path).unwrap();
    assert!(text.contains("// remote preference"));
    assert!(text.contains("// pi preference"));
    assert!(!text.contains("runon_enabled"));
    let value: Value = serde_json::from_str(&crate::jsonc::strip_jsonc(&text)).unwrap();
    assert_eq!(
        value["remote_exec"],
        json!({"enabled":false,"default_demand":"linux"})
    );
    assert_eq!(value["bash"], json!({"enabled":true}));
    assert_eq!(value["harnesses"]["pi"]["remote_exec"]["enabled"], true);
    assert_eq!(
        value["harnesses"]["opencode"]["remote_exec"]["enabled"],
        false
    );
    assert!(notice.contains("AFT updated"), "{notice}");
    for key in [
        "bash.runon_enabled",
        "harnesses.pi.bash.runon_enabled",
        "harnesses.opencode.bash.runon_enabled",
    ] {
        assert!(notice.contains(key), "{notice}");
    }
    assert_eq!(auto_migrate_user_config(&path), None);
    let current = r#"{"remote_exec":{"enabled":true}}"#;
    assert!(!migrate_user_config_text(current).unwrap().changed);
}

#[test]
fn retired_runon_project_fix_only_drops_the_old_gate() {
    let migration = migrate_config_text(
        r#"{"remote_exec":{"enabled":true},"bash":{"runon_enabled":false}}"#,
        FixTier::Project,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&migration.text).unwrap(),
        json!({"remote_exec":{"enabled":true},"bash":{}})
    );
}

/// `doctor --fix` rewrites `views.idle_checkout_hours` to `idle.checkout_hours`
/// (clamped like the load-time translation) and deletes the removed
/// data-layer keys, leaving a file that uses none of them.
#[test]
fn doctor_fix_moves_idle_checkout_hours_and_deletes_removed_data_layer_keys() {
    for tier in [FixTier::User, FixTier::Project] {
        let migration = migrate_config_text(DATA_LAYER_FILE, tier).unwrap();
        assert!(migration.changed);
        assert!(migration.text.contains("// index settings"));
        let value: Value =
            serde_json::from_str(&crate::jsonc::strip_jsonc(&migration.text)).unwrap();
        assert_eq!(
            value,
            json!({
                "idle": {"root_ttl_minutes": 20, "checkout_hours": 8760},
                "harnesses": {"pi": {"edit_mode": "hashline", "idle": {"checkout_hours": 12}}}
            }),
            "{}",
            migration.text
        );
        assert!(!migrate_config_text(&migration.text, tier).unwrap().changed);
        let mut fixed = value.as_object().unwrap().clone();
        let check =
            feature_config::translate_document(&mut fixed, feature_config::DocumentTier::Project);
        assert!(!check.legacy_input, "{:?}", check.retired_keys);
    }
    // An explicit idle.checkout_hours wins over the retired key.
    let migration = migrate_config_text(
        r#"{"views":{"idle_checkout_hours":2},"idle":{"checkout_hours":5}}"#,
        FixTier::Project,
    )
    .unwrap();
    assert_eq!(
        serde_json::from_str::<Value>(&migration.text).unwrap(),
        json!({"idle": {"checkout_hours": 5}})
    );
    // A file whose only change is a removed key is still rewritten by doctor.
    let migration =
        migrate_config_text(r#"{"worktree":{"ram_overlay":true}}"#, FixTier::User).unwrap();
    assert!(migration.changed);
    assert_eq!(
        serde_json::from_str::<Value>(&migration.text).unwrap(),
        json!({})
    );
}

#[test]
fn only_doctor_fix_deletes_the_ignored_card_check() {
    for tier in [FixTier::User, FixTier::Project] {
        let text = r#"{"approvals":{"card_check":"tap_and_check"},"memory":"lean","harnesses":{"pi":{"approvals":{"card_check":"tap"},"memory":"lean"}}}"#;
        let migration = migrate_config_text(text, tier).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&migration.text).unwrap(),
            serde_json::json!({"memory":"lean","harnesses":{"pi":{"memory":"lean"}}})
        );
        assert!(!migrate_user_config_text(text).unwrap().changed);
    }
}

#[test]
fn doctor_fix_deletes_callgraph_chunk_size_from_base_and_harnesses() {
    for tier in [FixTier::User, FixTier::Project] {
        let migration = migrate_config_text(r#"{"callgraph_chunk_size":100,"harnesses":{"pi":{"callgraph_chunk_size":1,"memory":"lean"}}}"#, tier).unwrap();
        assert!(migration.changed);
        let value: Value = serde_json::from_str(&migration.text).unwrap();
        assert_eq!(value, json!({"harnesses":{"pi":{"memory":"lean"}}}));
        assert!(!migrate_config_text(&migration.text, tier).unwrap().changed);
    }
}

/// The automatic rewrite of the user file moves `views.idle_checkout_hours`
/// but keeps the removed keys for the loader to refuse. Its notice names only
/// the key it moved; removing refused keys requires an explicit doctor fix.
/// A file whose only old keys are removed keys is not rewritten at all.
#[test]
fn automatic_user_rewrite_moves_idle_checkout_hours_but_keeps_removed_keys() {
    let _release = feature_config::override_running_release_for_test((0, 64));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    std::fs::write(&path, DATA_LAYER_FILE).unwrap();
    let outcome = auto_migrate_user_config(&path).expect("views.idle_checkout_hours migrates");
    let UserConfigMigration::Migrated { notice, .. } = outcome else {
        panic!("expected a rewrite, got {outcome:?}");
    };
    let text = std::fs::read_to_string(&path).unwrap();
    let value: Value = serde_json::from_str(&crate::jsonc::strip_jsonc(&text)).unwrap();
    assert_eq!(
        value,
        json!({
            "views": {"enabled": true, "callgraph_copies": 2},
            "worktree": {"ram_overlay": false},
            "idle": {"root_ttl_minutes": 20, "checkout_hours": 8760},
            "harnesses": {"pi": {"views": {"enabled": false}, "edit_mode": "hashline", "idle": {"checkout_hours": 12}}}
        }),
        "{text}"
    );
    assert!(notice.contains("views.idle_checkout_hours"), "{notice}");
    assert!(!notice.contains("views.enabled"), "{notice}");
    assert!(!notice.contains("ram_overlay"), "{notice}");
    assert_eq!(auto_migrate_user_config(&path), None);

    let removed_only = dir.path().join("removed.jsonc");
    let input = r#"{"views":{"enabled":true},"worktree":{"ram_overlay":false}}"#;
    std::fs::write(&removed_only, input).unwrap();
    assert_eq!(auto_migrate_user_config(&removed_only), None);
    assert_eq!(std::fs::read_to_string(&removed_only).unwrap(), input);
    assert!(backups(dir.path()).len() == 1, "{:?}", backups(dir.path()));
}

#[test]
fn storage_cache_dir_rewrites_legacy_user_values_without_changing_resolution() {
    use crate::config_resolve::{resolve_config, ConfigTier};
    use serde_json::json;

    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("aft.jsonc");
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap();
    let resolve = |doc: &str| {
        resolve_config(&[ConfigTier {
            tier: "user".into(),
            source: user.display().to_string(),
            doc: doc.into(),
        }])
    };
    for (legacy, choice, expected_dir, opt_out, replacement) in [
        (
            "null",
            json!({"kind": "main_disk"}),
            None,
            true,
            "storage.cache_dir null → storage.cache_dir main_disk",
        ),
        (
            r#""~/aft-cache""#,
            json!({"kind": "dir", "path": "~/aft-cache"}),
            Some(home.join("aft-cache")),
            false,
            "storage.cache_dir string → storage.cache_dir dir",
        ),
    ] {
        let legacy = format!(r#"{{"storage":{{"cache_dir":{legacy}}}}}"#);
        std::fs::write(&user, &legacy).unwrap();
        let Some(UserConfigMigration::Migrated { backup, notice, .. }) =
            auto_migrate_user_config(&user)
        else {
            panic!("legacy cache choice should be rewritten: {legacy}");
        };
        assert!(notice.contains(replacement), "{notice}");
        assert_eq!(std::fs::read_to_string(backup).unwrap(), legacy);
        let rewritten = std::fs::read_to_string(&user).unwrap();
        let raw: Value = serde_json::from_str(&rewritten).unwrap();
        assert_eq!(raw["storage"]["cache_dir"], choice);
        for doc in [&legacy, &rewritten] {
            let result = resolve(doc);
            assert!(result.errors.is_empty(), "{doc}: {:?}", result.errors);
            assert_eq!(result.config.cache_dir, expected_dir);
            assert_eq!(result.config.cache_dir_opt_out, opt_out);
            assert!(result.config.cache_config_unknown.is_none());
        }
        assert!(auto_migrate_user_config(&user).is_none());
    }

    for doc in [
        r#"{"storage":{}}"#,
        r#"{"storage":{"cache_dir":{"kind":"default"}}}"#,
    ] {
        std::fs::write(&user, doc).unwrap();
        assert!(auto_migrate_user_config(&user).is_none());
        assert_eq!(std::fs::read_to_string(&user).unwrap(), doc);
        let result = resolve(doc);
        assert!(result.errors.is_empty());
        assert!(result.config.cache_dir.is_none());
        assert!(!result.config.cache_dir_opt_out);
    }
}

#[test]
fn settings_shapes_rewrite_user_with_backup_and_project_with_notice() {
    use serde_json::json;

    let temp = tempfile::tempdir().unwrap();
    let user = temp.path().join("aft.jsonc");
    let legacy = r#"{
        // Keep this note.
        "bash": false,
        "lsp": {"idle_minutes": "never", "servers": {"rust": {"initialization_options": {"checkOnSave": true, "other": null}}}},
        "inspect": {"duplicates": {"expected_mirrors": [["src/**", "mirror/**"]]}},
        "harnesses": {"pi": {"bash": true}}
    }"#;
    std::fs::write(&user, legacy).unwrap();
    let Some(UserConfigMigration::Migrated { backup, notice, .. }) =
        auto_migrate_user_config(&user)
    else {
        panic!("the user file should be rewritten");
    };
    assert_eq!(std::fs::read_to_string(backup).unwrap(), legacy);
    let migrated = std::fs::read_to_string(&user).unwrap();
    assert!(migrated.contains("// Keep this note."));
    let migrated: Value = serde_json::from_str(&crate::jsonc::strip_jsonc(&migrated)).unwrap();
    assert_eq!(
        migrated["bash"],
        json!({"enabled": false, "rewrite": false, "compress": false, "background": false})
    );
    assert_eq!(
        migrated["harnesses"]["pi"]["bash"],
        json!({"enabled": true,"rewrite": true,"compress": true,"background": true})
    );
    assert_eq!(migrated["lsp"]["idle_shutdown"], false);
    assert!(!migrated["lsp"]
        .as_object()
        .unwrap()
        .contains_key("idle_minutes"));
    assert_eq!(
        migrated["inspect"]["duplicates"]["expected_mirrors"],
        json!([{"source":"src/**","mirror":"mirror/**"}])
    );
    let options: Value = serde_json::from_str(
        migrated["lsp"]["servers"]["rust"]["initialization_options"]
            .as_str()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(options, json!({"checkOnSave": true, "other": null}));
    assert!(auto_migrate_user_config(&user).is_none());

    let mut project: Value = serde_json::from_str(&crate::jsonc::strip_jsonc(legacy)).unwrap();
    let translated = feature_config::translate_document(
        project.as_object_mut().unwrap(),
        feature_config::DocumentTier::Project,
    );
    let mut expected_project = migrated.clone();
    expected_project["harnesses"]["pi"]["bash"]
        .as_object_mut()
        .unwrap()
        .remove("enabled");
    assert_eq!(project, expected_project);
    let project_notice =
        feature_config::project_retired_keys_notice("/project/.cortexkit/aft.jsonc", &translated);
    for replacement in [
        "bash.enabled",
        "lsp.idle_shutdown",
        "source and mirror objects",
        "initialization_options → JSON text",
    ] {
        assert!(notice.contains(replacement), "user: {notice}");
        assert!(
            project_notice.contains(replacement),
            "project: {project_notice}"
        );
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LockStep {
    BeforeAttempt,
    Contended,
}

type LockHook = Box<dyn FnMut(LockStep)>;

thread_local! {
    static MIGRATION_LOCK_HOOK: std::cell::RefCell<Option<LockHook>> = const {
        std::cell::RefCell::new(None)
    };
}

pub(super) fn migration_lock_hook(step: LockStep) {
    MIGRATION_LOCK_HOOK.with(|hook| {
        if let Some(hook) = hook.borrow_mut().as_mut() {
            hook(step);
        }
    });
}

#[test]
fn three_migration_loaders_never_hold_the_lock_at_once() {
    use std::sync::mpsc::channel;
    use std::time::SystemTime;

    let dir = tempfile::tempdir().unwrap();
    let target = dir.path().join("aft.jsonc");
    let lock = dir.path().join(".aft.jsonc.migrate.lock");
    let stale = std::fs::File::create(&lock).unwrap();
    stale
        .set_modified(SystemTime::now() - Duration::from_secs(120))
        .unwrap();
    drop(stale);
    let (step_tx, step_rx) = channel();
    let (go_tx, go_rx) = channel();
    let loader_a = {
        let target = target.clone();
        std::thread::spawn(move || {
            let mut steps = [LockStep::BeforeAttempt, LockStep::Contended].into_iter();
            let mut next = steps.next();
            MIGRATION_LOCK_HOOK.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move |step| {
                    if next == Some(step) {
                        next = steps.next();
                        step_tx.send(step).unwrap();
                        go_rx.recv_timeout(Duration::from_secs(30)).unwrap();
                    }
                }));
            });
            acquire_migration_lock(&target)
        })
    };

    // A sees the old lock file. B takes the lock while A is paused.
    assert_eq!(
        step_rx.recv_timeout(Duration::from_secs(30)).unwrap(),
        LockStep::BeforeAttempt
    );
    let loader_b = acquire_migration_lock(&target);
    assert!(matches!(loader_b, LockAttempt::Acquired(_)));
    go_tx.send(()).unwrap();

    // A has encountered B's live lock. C tries to acquire it while A is
    // paused again and B is still holding it.
    assert_eq!(
        step_rx.recv_timeout(Duration::from_secs(30)).unwrap(),
        LockStep::Contended
    );
    let lock_remained = lock.exists();
    let (attempt_tx, attempt_rx) = channel();
    std::thread::spawn(move || {
        let _ = attempt_tx.send(acquire_migration_lock(&target));
    });
    let loader_c = attempt_rx
        .recv_timeout(MIGRATION_LOCK_WAIT + Duration::from_secs(5))
        .unwrap();
    go_tx.send(()).unwrap();
    let loader_a = loader_a.join().unwrap();

    let holders = [&loader_a, &loader_b, &loader_c]
        .into_iter()
        .filter(|attempt| matches!(attempt, LockAttempt::Acquired(_)))
        .count();
    assert_eq!(holders, 1, "more than one loader holds the migration lock");
    assert!(matches!(loader_a, LockAttempt::Busy));
    assert!(matches!(loader_c, LockAttempt::Busy));
    assert!(lock_remained, "A moved the lock file while B held it");
}

#[test]
fn config_migration_failure_reason_names_the_settings_file() {
    let _release = feature_config::override_running_release_for_test((0, 64));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.jsonc");
    fs::write(&path, TRANSLATED_USER_FILE).unwrap();
    let outcome = auto_migrate_user_config_with_writer(&path, |_, _, _, _| {
        Err(io::Error::other("injected publish failure"))
    })
    .expect("reported failure");
    let UserConfigMigration::NotMigrated { reason, notice, .. } = &outcome else {
        panic!("a failed publish must be reported: {outcome:?}");
    };
    let target = fs::canonicalize(&path).unwrap();
    assert!(!reason.contains(" at /:"), "{reason}");
    assert!(
        reason.contains(&format!(
            "publish settings at {}: injected publish failure",
            target.display()
        )),
        "{reason}"
    );
    assert!(!notice.contains(" at /:"), "{notice}");
}

#[test]
fn settings_approval_keeps_the_user_file_and_translates_its_old_names_in_memory() {
    use crate::settings_approval::with_approval_for_test;

    // `search_index` is refused on load, `views.idle_checkout_hours` only since 0.65.
    let _release = feature_config::override_running_release_for_test((0, 65));
    const OLD: &str =
        "{\n  // Mine.\n  \"search_index\": false,\n  \"views\": {\"idle_checkout_hours\": 7}\n}\n";
    let load = |dir: &Path, user: &Path| {
        with_backup_dir_for_test(&dir.join("data"), || {
            crate::subc_config::read_local_cortexkit_config_tiers_with_migration(
                Some(user),
                &dir.join("project"),
            )
        })
    };
    for on in [Some(true), None] {
        let dir = tempfile::tempdir().unwrap();
        let user = dir.path().join("aft.jsonc");
        fs::write(&user, OLD).unwrap();
        let (tiers, migration) = with_approval_for_test(on, || load(dir.path(), &user));
        assert_eq!(migration, None, "{on:?}: nothing was changed or reported");
        assert_eq!(fs::read_to_string(&user).unwrap(), OLD, "{on:?}");
        assert!(!dir.path().join("data").exists(), "{on:?}: no copy either");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "{on:?}");

        let resolved = crate::config_resolve::resolve_config(&tiers);
        assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
        assert!(!resolved.config.indexes.trigram);
        let catalog =
            with_approval_for_test(on, || crate::subc_config::catalog_user_config(Some(&user)));
        assert!(!catalog.unwrap().indexes.trigram, "{on:?}");

        // The same text as after a rewrite, once approval is off.
        let (rewritten, migration) =
            with_approval_for_test(Some(false), || load(dir.path(), &user));
        assert!(matches!(
            migration,
            Some(UserConfigMigration::Migrated { .. })
        ));
        assert_eq!(rewritten[0].doc, tiers[0].doc, "{on:?}");
        assert_eq!(fs::read_to_string(&user).unwrap(), tiers[0].doc, "{on:?}");
    }
}

#[test]
fn settings_approval_keeps_a_settings_file_at_its_old_place() {
    use crate::settings_approval::with_approval_for_test;

    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old/aft.jsonc");
    let new = dir.path().join("new/aft.jsonc");
    fs::create_dir_all(old.parent().unwrap()).unwrap();
    fs::write(&old, TRANSLATED_USER_FILE).unwrap();
    let relocate = || {
        with_backup_dir_for_test(&dir.path().join("data"), || {
            migrate_user_config_to(&old, &new, 1024 * 1024, |path| fs::remove_file(path)).unwrap()
        })
    };
    for on in [Some(true), None] {
        assert_eq!(with_approval_for_test(on, relocate), None, "{on:?}");
        assert_eq!(fs::read_to_string(&old).unwrap(), TRANSLATED_USER_FILE);
        assert!(!new.parent().unwrap().exists(), "{on:?}");
    }
    with_approval_for_test(Some(false), relocate).expect("moved");
    assert!(new.is_file() && !old.exists());
}

use aft_base::config::ProjectFilters;
use aft_base::config_resolve::{resolve_config, resolve_config_for_harness, ConfigTier};
use aft_base::harness::Harness;

use crate::compress;

fn tier(tier: &str, doc: &str) -> ConfigTier {
    ConfigTier {
        tier: tier.to_string(),
        source: format!("/tmp/{tier}/aft.jsonc"),
        doc: doc.to_string(),
    }
}

#[test]
fn project_filters_are_user_top_level_only() {
    let harness = Some(&Harness::Opencode);
    let project_base = tier("project", r#"{"bash":{"project_filters":"always"}}"#);
    let project_harness = tier(
        "project",
        r#"{"harnesses":{"opencode":{"bash":{"project_filters":"always","compress":true}}}}"#,
    );
    let root = tempfile::tempdir().unwrap();
    let storage = tempfile::tempdir().unwrap();
    let filters = compress::project_filter_dir(root.path());
    std::fs::create_dir_all(&filters).unwrap();
    std::fs::write(
        filters.join("project.toml"),
        "[filter]\nmatches = [\"project-fixture\"]\n",
    )
    .unwrap();
    for project in [project_base.clone(), project_harness] {
        let result = resolve_config_for_harness(&[project], harness);
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        assert!(result.config.experimental_bash_compress);
        assert_eq!(
            result.config.bash.project_filters,
            ProjectFilters::TrustedOnly
        );
        assert!(result
            .dropped
            .iter()
            .any(|drop| drop.key == "bash.project_filters"
                && drop.tier == "project"
                && drop.reason == "security: this setting only honors user-level config and project values are ignored"));
        let registry = compress::build_registry_for_paths(
            Harness::Opencode,
            Some(storage.path()),
            Some(root.path()),
            result.config.bash.project_filters,
        );
        assert!(registry.lookup("project-fixture").is_none());
    }

    let user = tier(
        "user",
        r#"{"bash":{"project_filters":"always"},"harnesses":{"opencode":{"bash":{"project_filters":"trusted_only","compress":false}}}}"#,
    );
    let result = resolve_config_for_harness(&[user, project_base], harness);
    assert!(result.errors.is_empty(), "{:?}", result.errors);
    assert_eq!(result.config.bash.project_filters, ProjectFilters::Always);
    assert!(!result.config.experimental_bash_compress);
    assert!(result
        .dropped
        .iter()
        .any(|drop| drop.key == "bash.project_filters"
            && drop.tier == "user"
            && drop.reason == "This setting must be at the top level of the user settings file."));
}

#[test]
fn project_filters_always_keeps_explicit_boolean_compression_off() {
    let resolved = resolve_config(&[tier(
        "user",
        r#"{"bash":{"compress":false,"project_filters":"always"}}"#,
    )]);
    assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
    assert_eq!(resolved.config.bash.project_filters, ProjectFilters::Always);
    assert!(!resolved.config.experimental_bash_compress);
    let output = "\x1b[31moutput\x1b[0m\n";
    assert_eq!(
        compress::compress(
            "project-fixture",
            output.into(),
            resolved.config.experimental_bash_compress,
            &compress::toml_filter::FilterRegistry::default(),
        ),
        output
    );
}

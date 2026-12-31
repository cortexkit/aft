//! Resolve the user and project settings tiers against pinned outcomes.
//!
//! The fixtures cover legacy spellings, shell and file access, and settings
//! that a project cannot change.

use std::fs;
use std::path::{Path, PathBuf};

use aft::config::Config;
use aft::config_resolve::{resolve_config_for_harness, ConfigTier, ResolveResult};
use aft::feature_config::REMOVED_OPENCODE_PATHS;
use aft::harness::Harness;
use aft::hashline::integration::RegistrationRequest;
use serde_json::{json, Value};
use std::str::FromStr;

fn fixtures_root() -> PathBuf {
    crate::helpers::cargo_manifest_dir()
        .join("tests")
        .join("fixtures")
        .join("config_parity")
}

/// A cache path needs a drive letter to be absolute on Windows.
const ABSOLUTE_ROOT_PLACEHOLDER: &str = "{ABSOLUTE_ROOT}";
const PINNED_FIELDS: [&str; 8] = [
    "disabled_tools",
    "indexes",
    "aft_search_registered",
    "hashline_enabled",
    "file_access",
    "experimental_bash_background",
    "experimental_bash_compress",
    "experimental_bash_rewrite",
];

fn platform_fixture_text(text: &str) -> String {
    let root = if cfg!(windows) { "C:" } else { "" };
    text.replace(ABSOLUTE_ROOT_PLACEHOLDER, root)
}

/// Read a tier file if present; returns None when the file is absent (case has
/// no tier at that level).
fn read_tier(dir: &Path, filename: &str, tier: &str) -> Option<ConfigTier> {
    let path = dir.join(filename);
    let doc = platform_fixture_text(&fs::read_to_string(&path).ok()?);
    Some(ConfigTier {
        tier: tier.to_string(),
        source: filename.to_string(),
        doc,
    })
}

/// Sort the `disabled_lsp` array (HashSet-backed → nondeterministic serialize
/// order) so equality is order-independent.
fn normalize(value: &mut Value) {
    if let Value::Object(map) = value {
        if let Some(Value::Array(arr)) = map.get_mut("disabled_lsp") {
            arr.sort_by_key(std::string::ToString::to_string);
        }
    }
}

fn read_harness(dir: &Path) -> Harness {
    let path = dir.join("harness.json");
    let value = fs::read_to_string(path)
        .ok()
        .and_then(|doc| serde_json::from_str::<String>(&doc).ok())
        .unwrap_or_else(|| "opencode".to_string());
    Harness::from_str(&value)
        .unwrap_or_else(|error| panic!("invalid fixture harness {value:?}: {error}"))
}

/// Keep raw inputs for the resolver's refusals of removed setting names.
fn contains_removed_settings(user: &ConfigTier) -> bool {
    resolve_config_for_harness(std::slice::from_ref(user), None)
        .errors
        .iter()
        .any(|error| {
            error.starts_with("removed_config_key:")
                && (REMOVED_OPENCODE_PATHS
                    .iter()
                    .any(|(path, _)| error.contains(path))
                    || aft::feature_config::REMOVED_DATA_LAYER_PATHS
                        .iter()
                        .chain(&aft::feature_config::REMOVED_PROVIDER_ENV_PATHS)
                        .any(|path| error.contains(path)))
        })
}

fn resolve_case(dir: &Path) -> ResolveResult {
    let mut tiers = Vec::new();
    if let Some(mut user) = read_tier(dir, "user.jsonc", "user") {
        // Test the user file after the same rewrite used when loading settings.
        // Inputs with removed keys or invalid syntax still test raw refusals.
        if !contains_removed_settings(&user) {
            if let Ok(migration) = aft::config_fix::migrate_user_config_text(&user.doc) {
                user.doc = migration.text;
            }
        }
        tiers.push(user);
    }
    if let Some(project) = read_tier(dir, "project.jsonc", "project") {
        tiers.push(project);
    }

    let harness = read_harness(dir);
    resolve_config_for_harness(&tiers, Some(&harness))
}

fn assert_case(dir: &Path) -> Option<String> {
    let case = dir.file_name().unwrap().to_string_lossy().to_string();
    let result = resolve_case(dir);

    let golden: Value = serde_json::from_str(
        &fs::read_to_string(dir.join("expected.json")).expect("read expected.json"),
    )
    .expect("parse expected.json");

    if case.starts_with("local_secrets_") {
        // A project or harness block cannot opt in for the user.
        let want = case == "local_secrets_user_true";
        assert_eq!(aft::local_secret::setting::enabled(&result.config), want);
        let dropped = result.dropped.iter().any(|drop| {
            drop.key == aft::feature_config::LOCAL_SECRET_ENABLED_PATH
                && if case == "local_secrets_project_attempt" {
                    drop.tier == "project" && drop.reason.contains("only honors user-level config")
                } else {
                    drop.tier == "user" && drop.reason.contains("only the user-tier base")
                }
        });
        assert_eq!(dropped, case != "local_secrets_absent", "case `{case}`");
    }

    let actual = snapshot(&result);
    if actual != golden {
        let mut paths = Vec::new();
        diff_paths("", &actual, &golden, &mut paths);
        return Some(format!("case `{case}`: differing paths {paths:?}"));
    }
    if result.errors.is_empty() {
        let disabled = golden["disabled_tools"].as_array().unwrap();
        let hashline_expected = golden["hashline_enabled"] == true
            && !disabled.contains(&json!("read"))
            && !disabled.contains(&json!("edit"));
        let resolved = result.config;
        let registration = RegistrationRequest {
            configured_enabled: resolved.hashline_enabled,
            edit_slot_survives: resolved.tool_registered("edit"),
            read_slot_survives: resolved.tool_registered("read"),
        };
        if registration.effective() != hashline_expected {
            return Some(format!(
                "case `{case}`: effective hashline expected {hashline_expected}"
            ));
        }
    }
    None
}

/// Collect the JSON paths where two values differ, with both sides.
fn diff_paths(prefix: &str, resolved: &Value, want: &Value, out: &mut Vec<String>) {
    match (resolved, want) {
        (Value::Object(left), Value::Object(right)) => {
            let mut keys: Vec<&String> = left.keys().chain(right.keys()).collect();
            keys.sort();
            keys.dedup();
            for key in keys {
                let path = format!("{prefix}.{key}");
                diff_paths(
                    &path,
                    left.get(key).unwrap_or(&Value::Null),
                    right.get(key).unwrap_or(&Value::Null),
                    out,
                );
            }
        }
        (left, right) if left != right => {
            out.push(format!("{prefix}: resolved={left} expected={right}"));
        }
        _ => {}
    }
}

#[test]
fn config_parity_resolves_captured_tiers_to_pinned_outcomes() {
    let cases = fixture_cases();
    let failures = with_provider_key(|| {
        cases
            .iter()
            .filter_map(|dir| assert_case(dir))
            .collect::<Vec<_>>()
    });
    assert!(
        failures.is_empty(),
        "{} parity mismatch(es):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
}

fn fixture_cases() -> Vec<PathBuf> {
    let root = fixtures_root();
    let mut cases: Vec<PathBuf> = fs::read_dir(&root)
        .unwrap_or_else(|e| panic!("read fixtures dir {}: {e}", root.display()))
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    cases.sort();

    assert!(cases.len() >= 394, "lost resolver fixture inputs");
    cases
}

fn with_provider_key<T>(run: impl FnOnce() -> T) -> T {
    let _env = crate::test_helpers::process_env_lock();
    const KEY: &str = "AFT_CONFIG_PARITY_PROVIDER_KEY";
    let previous = std::env::var_os(KEY);
    std::env::set_var(KEY, "fixture-provider-key");
    let result = run();
    if let Some(previous) = previous {
        std::env::set_var(KEY, previous);
    } else {
        std::env::remove_var(KEY);
    }
    result
}

// Store only the changed settings and explicitly pinned decisions, so a
// resolver change is visible without copying every default into each case.
fn omit_defaults(actual: &mut Value, defaults: &Value) {
    if let (Value::Object(actual), Value::Object(defaults)) = (actual, defaults) {
        actual.retain(|key, value| {
            let Some(default) = defaults.get(key) else {
                return true;
            };
            if value == default {
                return false;
            }
            omit_defaults(value, default);
            true
        });
    }
}

fn snapshot(result: &ResolveResult) -> Value {
    if !result.errors.is_empty() {
        return json!({"rejected": result.errors});
    }
    let mut actual = serde_json::to_value(&result.config).unwrap();
    let mut defaults = serde_json::to_value(Config::default()).unwrap();
    for key in PINNED_FIELDS {
        defaults.as_object_mut().unwrap().remove(key);
    }
    normalize(&mut actual);
    normalize(&mut defaults);
    omit_defaults(&mut actual, &defaults);
    if result.config.cache_dir_opt_out {
        actual["cache_dir_opt_out"] = Value::Bool(true);
    }
    if let Some(path) = actual["cache_dir"].as_str() {
        if path == platform_fixture_text("{ABSOLUTE_ROOT}/aft-cache") {
            actual["cache_dir"] = json!("{ABSOLUTE_ROOT}/aft-cache");
        }
    }
    actual
}

#[test]
#[ignore = "rewrites the pinned resolver outcomes"]
fn config_parity_record_resolved_outcomes() {
    let output = std::env::var_os("AFT_CONFIG_PARITY_OUT")
        .map(PathBuf::from)
        .unwrap_or_else(fixtures_root);
    with_provider_key(|| {
        for dir in fixture_cases() {
            let expected = snapshot(&resolve_case(&dir));
            let mut text = serde_json::to_string_pretty(&expected).unwrap();
            text.push('\n');
            let case_output = output.join(dir.file_name().unwrap());
            fs::create_dir_all(&case_output).unwrap();
            let path = case_output.join("expected.json");
            fs::write(&path, text)
                .unwrap_or_else(|error| panic!("write {}: {error}", path.display()));
        }
    });
}

#[test]
fn config_parity_lsp_policy_is_resolved_in_rust() {
    let resolve = |doc: Value| {
        let result = resolve_config_for_harness(
            &[ConfigTier {
                tier: "user".into(),
                source: "user.jsonc".into(),
                doc: doc.to_string(),
            }],
            None,
        );
        assert!(result.errors.is_empty(), "{:?}", result.errors);
        result.config
    };

    let custom = resolve(json!({"lsp": {"servers": {"tinymist": {
        "extensions": [".typ", "typ"], "binary": "tinymist", "args": ["serve"],
        "root_markers": [".git", "typst.toml"], "disabled": true
    }}}}));
    let [server] = custom.lsp_servers.as_slice() else {
        panic!("expected one custom server")
    };
    assert_eq!(server.id, "tinymist");
    assert_eq!(server.extensions, ["typ", "typ"]);
    assert_eq!(server.binary, "tinymist");
    assert_eq!(server.args, ["serve"]);
    assert_eq!(server.root_markers, [".git", "typst.toml"]);
    assert!(server.disabled);

    for (doc, expected_ty, disabled) in [
        (
            json!({"lsp": {"python": "ty", "disabled": ["yamlls"]}}),
            true,
            vec!["yamlls", "python"],
        ),
        (
            json!({"experimental": {"lsp_ty": true}, "lsp": {"python": "pyright"}}),
            false,
            vec!["ty"],
        ),
        (
            json!({"experimental": {"lsp_ty": false}, "lsp": {"python": "auto", "disabled": ["pyright"]}}),
            false,
            vec!["pyright"],
        ),
        (json!({"lsp": {}}), false, vec![]),
    ] {
        let config = resolve(doc);
        assert_eq!(config.experimental_lsp_ty, expected_ty);
        assert_eq!(config.disabled_lsp.len(), disabled.len());
        assert!(disabled.iter().all(|id| config.disabled_lsp.contains(*id)));
    }
}

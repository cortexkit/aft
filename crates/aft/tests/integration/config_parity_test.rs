//! Cross-language parity gate for the Rust config resolver.
//!
//! Resolve the tiers captured from the standalone adapters by
//! `scripts/capture-config-parity.ts` against pinned policy outcomes. The
//! capture also checks the decisions the hosts make locally against the same
//! expectations (registration, edit mode, and index switches).

use std::fs;
use std::path::{Path, PathBuf};

use aft::config::{Config, UserServerDef};
use aft::config_resolve::{resolve_config_for_harness, ConfigTier};
use aft::feature_config::{validate_resolved_config, REMOVED_OPENCODE_PATHS};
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

/// Placeholder the capture script writes in front of paths that must be
/// absolute, such as an accepted `storage.cache_dir`. `/aft-cache` is absolute
/// on macOS and Linux but relative on Windows (no drive letter), so one fixture
/// spelling cannot be absolute everywhere.
const ABSOLUTE_ROOT_PLACEHOLDER: &str = "{ABSOLUTE_ROOT}";
const SHARED_DECISIONS: [&str; 4] = [
    "disabled_tools",
    "indexes",
    "aft_search_registered",
    "hashline_enabled",
];

/// Replace the placeholder with an absolute root for this platform: empty on
/// Unix (`{ABSOLUTE_ROOT}/aft-cache` becomes `/aft-cache`) and a drive letter
/// on Windows (`C:/aft-cache`). Applied to the tier files and the golden alike,
/// so both sides of the comparison carry the same platform path.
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
        source: path.to_string_lossy().to_string(),
        doc,
    })
}

/// Recursively overlay pinned policy outcomes; unlisted Rust-only fields keep
/// their defaults so an unexpected effect of a tier still fails the test.
fn overlay(base: &mut Value, over: &Value) {
    match (base, over) {
        (Value::Object(base_map), Value::Object(over_map)) => {
            for (k, v) in over_map {
                overlay(base_map.entry(k.clone()).or_insert(Value::Null), v);
            }
        }
        (base_slot, over_val) => {
            *base_slot = over_val.clone();
        }
    }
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

/// The pinned outcomes omit empty `UserServerDef` fields (extensions/env/
/// initialization_options) that the resolved Config fills with type defaults.
/// Rebuild each golden `lsp_servers` element on top of `UserServerDef::default()`
/// so the comparison reflects the same fully-populated shape the resolver emits
/// — this is a harness fidelity concern, not resolver behavior.
fn fill_server_defaults(golden: &mut Value) {
    let Some(Value::Array(servers)) = golden.get_mut("lsp_servers") else {
        return;
    };
    let default_server = serde_json::to_value(UserServerDef::default()).unwrap();
    for element in servers.iter_mut() {
        let mut filled = default_server.clone();
        overlay(&mut filled, element);
        *element = filled;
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

/// Whether the plugins refuse this user file before the engine sees it: they
/// refuse the removed OpenCode prompt-server keys in every tier and the removed
/// data-layer and provider environment keys in user config. Older retired names still translate.
fn plugins_refuse_user_file(user: &ConfigTier) -> bool {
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

fn assert_case(dir: &Path) -> Option<String> {
    let case = dir.file_name().unwrap().to_string_lossy().to_string();

    // The adapters send user first, then project. Absent files contribute no
    // tier; the capture checks this order as well as the contents.
    let mut tiers = Vec::new();
    if let Some(mut user) = read_tier(dir, "user.jsonc", "user") {
        // The engine rewrites the user file to current keys before it resolves
        // it, and the plugins translate the user file in memory for that one
        // start, so feed the resolver the rewritten text. The exception is a
        // user file the plugins refuse outright: it never reaches the engine, so it stays as
        // written and both sides report its own refusal. A file the rewrite
        // cannot parse is also passed through for the resolver to reject.
        if !plugins_refuse_user_file(&user) {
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
    // The fixtures include retired keys such as `search_index`, `gh_read` and
    // `idle.lsp_ttl_minutes`. In the user file both languages apply their
    // current equivalents; a project file translates them with a notice.
    let result = resolve_config_for_harness(&tiers, Some(&harness));

    let golden: Value = serde_json::from_str(&platform_fixture_text(
        &fs::read_to_string(dir.join("expected.json")).expect("read expected.json"),
    ))
    .expect("parse expected.json");

    if case.starts_with("local_secrets_") {
        let want = golden
            .pointer("/secrets/local/enabled")
            .and_then(Value::as_bool)
            .expect("local secret fixture must explicitly pin the opt-in");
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

    // A rejected TypeScript load must be rejected by Rust with the same codes.
    if let Some(rejected) = golden.get("rejected") {
        let mut want: Vec<String> =
            serde_json::from_value(rejected.clone()).expect("rejected codes");
        // Keep the 0.x loader's refusal codes and keys, but expect current guidance.
        for error in &mut want {
            if let Some(code) = error.strip_suffix("; run npx @cortexkit/aft doctor --fix") {
                *error = format!("{code}; run ck doctor");
            }
        }
        // The engine names the refused `bash.env` key and the plugin reports
        // the section code; both reject the same candidate for the same
        // reason, so code the engine's message as that section.
        let got: Vec<String> = result
            .errors
            .iter()
            .map(|error| {
                if error.contains("blocked bash.env key") {
                    "invalid_security_config:bash".to_string()
                } else {
                    error.clone()
                }
            })
            .collect();
        return (got != want).then(|| {
            format!(
                "case `{case}`: rejection mismatch\n  resolved errors: {:?}\n  expected: {want:?}",
                result.errors
            )
        });
    }
    if !result.errors.is_empty() {
        // The engine refuses some `bash.env` names the plugin schema accepts.
        // Two reasons, both deliberate: the plugin's project-tier check runs
        // after the shared security-section classifier, so a refused project
        // name is reported only as a member of that section, and the plugin
        // schema cannot tell a user tier from a project tier on its own. The
        // refusal must still name the key, so a fixture cannot pass here by
        // having its environment field dropped silently.
        let refused_here = result
            .errors
            .iter()
            .all(|error| error.contains("blocked bash.env key"));
        if refused_here && case.starts_with("bash_env_") {
            return None;
        }
        return Some(format!(
            "case `{case}`: Rust rejected a config TypeScript accepted: {:?}",
            result.errors
        ));
    }
    // Shared decisions are compared directly; none can be filled from Rust
    // defaults. An omitted edit mode in a fixture explicitly means standard.
    if let Err(errors) = validate_resolved_config(&golden) {
        return Some(format!(
            "case `{case}`: golden is not a resolved config: {errors:?}"
        ));
    }
    let resolved = result.config;
    let disabled = golden["disabled_tools"].as_array().unwrap();
    let hashline_expected = golden["hashline_enabled"].as_bool() == Some(true)
        && !disabled.contains(&json!("read"))
        && !disabled.contains(&json!("edit"));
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
    let mut resolved_json = serde_json::to_value(&resolved).expect("serialize resolved config");
    let mut golden = golden;
    for key in SHARED_DECISIONS {
        let expected = golden
            .as_object_mut()
            .unwrap()
            .remove(key)
            .or_else(|| (key == "hashline_enabled").then_some(Value::Bool(false)));
        let actual = resolved_json.as_object_mut().unwrap().remove(key);
        if expected.is_none() || expected != actual {
            return Some(format!(
                "case `{case}`: {key}: got {actual:?}, expected {expected:?}"
            ));
        }
    }

    // The plugin omits the retired value; the binary rewrites the user file
    // before resolving it. Compare that handoff to the expected binary value.
    if let Some(binary_value) = golden
        .as_object_mut()
        .and_then(|object| object.remove("binary_outside_project"))
    {
        golden["file_access"]["outside_project"] = binary_value;
    }
    // Project env is evaluated behind the Bash trust check, separately from
    // the user environment these policy fixtures pin.
    golden
        .as_object_mut()
        .map(|object| object.remove("project_env"));
    fill_server_defaults(&mut golden);
    // The opt-out is process state and is not serialized with the resolved path.
    let cache_opt_out = golden
        .as_object_mut()
        .and_then(|object| object.remove("cache_dir_opt_out"))
        == Some(Value::Bool(true));
    if resolved.cache_dir_opt_out != cache_opt_out {
        return Some(format!(
            "case `{case}`: cache_dir_opt_out expected {cache_opt_out}"
        ));
    }
    let mut want_json = serde_json::to_value(Config::default()).expect("serialize default config");
    for key in SHARED_DECISIONS {
        want_json.as_object_mut().unwrap().remove(key);
    }
    overlay(&mut want_json, &golden);

    // The engine carries a project's validated `bash.env` in `project_env` for
    // `commands/bash.rs` to apply behind the trust check; it is not part of the
    // configure-params surface both sides compare here.
    resolved_json
        .get_mut("bash")
        .and_then(|bash| bash.as_object_mut())
        .map(|bash| bash.remove("project_env"));
    normalize(&mut resolved_json);
    normalize(&mut want_json);

    if resolved_json == want_json {
        None
    } else {
        let mut paths = Vec::new();
        diff_paths("", &resolved_json, &want_json, &mut paths);
        Some(format!("case `{case}`: differing paths {paths:?}"))
    }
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
    let root = fixtures_root();
    let mut cases: Vec<PathBuf> = fs::read_dir(&root)
        .unwrap_or_else(|e| panic!("read fixtures dir {}: {e}", root.display()))
        .filter_map(|entry| entry.ok().map(|e| e.path()))
        .filter(|p| p.is_dir())
        .collect();
    cases.sort();

    // The pinned baseline IDs are guarded by
    // spec/feature-config/check-parity-baseline.ts; this floor keeps the
    // feature-config cases (legacy mappings and list presence) as well.
    assert!(
        cases.len() >= 98,
        "expected at least 98 parity fixtures after capture regeneration, found {}",
        cases.len()
    );

    let _env = crate::test_helpers::process_env_lock();
    const KEY: &str = "AFT_CONFIG_PARITY_PROVIDER_KEY";
    let previous = std::env::var_os(KEY);
    std::env::set_var(KEY, "fixture-provider-key");
    let failures: Vec<String> = cases.iter().filter_map(|dir| assert_case(dir)).collect();
    if let Some(previous) = previous {
        std::env::set_var(KEY, previous);
    } else {
        std::env::remove_var(KEY);
    }
    assert!(
        failures.is_empty(),
        "{} parity mismatch(es):\n\n{}",
        failures.len(),
        failures.join("\n\n")
    );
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

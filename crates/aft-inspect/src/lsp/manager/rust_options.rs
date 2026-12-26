//! The initialization options that AFT adds for rust-analyzer.

use std::collections::HashMap;
use std::path::Path;

use super::cargo_target::rust_cargo_target_directory;
use super::{merge_json_override, ServerDef, ServerSandbox};
use crate::slog_info;

pub(super) fn disable_rust_cargo_options(options: &mut Option<serde_json::Value>) {
    // procMacro.enable implies build-script compilation even when the build
    // script flag is false. Override both, and checks, after user options.
    let mut disabled = serde_json::json!({
        "checkOnSave": false,
        "cargo": {"buildScripts": {"enable": false}},
        "procMacro": {"enable": false},
    });
    if let Some(configured) = options.take() {
        let mut merged = configured;
        merge_json_override(&mut merged, disabled);
        // rust-analyzer also accepts dotted initialization keys. A user's
        // flat spelling must not take precedence over the nested safety flags.
        if let Some(object) = merged.as_object_mut() {
            for key in ["cargo.buildScripts.enable", "procMacro.enable"] {
                if object.contains_key(key) {
                    object.insert(key.into(), serde_json::Value::Bool(false));
                }
            }
        }
        disabled = merged;
    }
    *options = Some(disabled);
}

pub(super) fn rust_initialization_options(def: &ServerDef) -> serde_json::Value {
    // Cargo holds its target directory lock throughout a check, including
    // time spent waiting for compiler resources. Isolate analyzer checks
    // so they cannot block the user's builds and tests. `true` nests under
    // Cargo's resolved target directory, including environment/config overrides.
    let mut options = serde_json::json!({"cargo": {"targetDir": true}});
    if let Some(configured) = def.initialization_options.clone() {
        merge_json_override(&mut options, configured);
    }
    options
}

pub(super) fn isolate_rust_build_dir(
    env: &HashMap<String, String>,
    root: &Path,
    options: &mut serde_json::Value,
    sandbox: Option<&dyn ServerSandbox>,
) {
    let target = match options.pointer("/cargo/targetDir") {
        Some(serde_json::Value::Bool(true)) => None,
        Some(serde_json::Value::String(path)) => Some(root.join(path)),
        _ => return,
    };
    if !root.join("Cargo.toml").is_file() {
        return;
    }
    let mut env = env.clone();
    if let Some(extra) = options
        .pointer("/cargo/extraEnv")
        .and_then(serde_json::Value::as_object)
    {
        for (key, value) in extra {
            if let Some(value) = value.as_str() {
                env.insert(key.clone(), value.to_string());
            }
        }
    }
    let environment_build_dir = env
        .get("CARGO_BUILD_BUILD_DIR")
        .cloned()
        .or_else(|| std::env::var("CARGO_BUILD_BUILD_DIR").ok())
        .is_some()
        || options
            .pointer("/check/extraEnv/CARGO_BUILD_BUILD_DIR")
            .is_some();
    let analyzer_target = match rust_cargo_target_directory(root, &env, sandbox) {
        Ok(cargo_target) => target.unwrap_or_else(|| cargo_target.join("rust-analyzer")),
        Err(reason) => {
            slog_info!("rust-analyzer Cargo directory lookup failed: {reason}");
            if !environment_build_dir {
                return;
            }
            target.unwrap_or_else(|| {
                root.join(
                    env.get("CARGO_TARGET_DIR")
                        .cloned()
                        .or_else(|| std::env::var("CARGO_TARGET_DIR").ok())
                        .or_else(|| env.get("CARGO_BUILD_TARGET_DIR").cloned())
                        .or_else(|| std::env::var("CARGO_BUILD_TARGET_DIR").ok())
                        .unwrap_or_else(|| "target".into()),
                )
                .join("rust-analyzer")
            })
        }
    };
    // Changing targetDir alone leaves a configured build-dir (and its lock)
    // shared with the user's cargo build. Keep intermediates in the analyzer's
    // target directory, just as Cargo does when no build-dir is configured.
    let build = analyzer_target.to_string_lossy().into_owned();
    merge_json_override(
        options,
        serde_json::json!({"cargo": {"extraEnv": {"CARGO_BUILD_BUILD_DIR": build}}}),
    );
    if options
        .pointer("/check/extraEnv/CARGO_BUILD_BUILD_DIR")
        .is_some()
    {
        options["check"]["extraEnv"]["CARGO_BUILD_BUILD_DIR"] = build.into();
    }
}

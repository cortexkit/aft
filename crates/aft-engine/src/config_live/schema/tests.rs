use super::*;
use std::collections::BTreeSet;
use subc_config::{Layer, LayerValue, RefusalCode, Schema, ValidationContext};

fn validated() -> Schema {
    Schema::new(settings_declaration()).expect("Subconscious accepts the declaration")
}

#[test]
fn config_settings_daemon_accepts_legacy_user_config() {
    let schema = validated();
    let mut user = json!({
        "gh_shim": {"binary_path": "/mock/bin/ck-aft"},
        "git": {"co_author": "auto"},
        "restrict_to_project_root": false,
        "semantic": {"backend": "synapse", "model": "mock-embed", "timeout_ms": 60000},
        "harnesses": {"opencode": {"bash": {"env": {"CARGO_INCREMENTAL": "1"}}}},
        "bash": {
            "subagent_background": true, "rewrite": true, "compress": true,
            "background": true, "disclaim_privacy": false
        },
        "remote_exec": {"enabled": true, "default_demand": "linux"},
        "subc": {"connection_file": "/mock/subc-connection.json"},
        "lsp": {"idle_minutes": 10, "worker_rust_analyzers": 0},
        "search": {"rerank": {"backend": "synapse", "model": "mock-reranker", "top_n": 20}},
        "github": {"read": true, "write": true, "shim": true},
        "disabled_tools": [],
        "indexes": {"trigram": true, "semantic": true}
    });
    let context = ValidationContext::new("aft", None);
    let base = schema.validate_layer(Layer::User, &user, &context);
    user.as_object_mut()
        .unwrap()
        .remove("restrict_to_project_root");
    let without_retired = schema.validate_layer(Layer::User, &user, &context);
    user["harnesses"]["opencode"]["restrict_to_project_root"] = json!(true);
    let harness = schema.validate_layer(Layer::User, &user, &context);
    assert!(
        base.is_ok() && without_retired.is_ok() && harness.is_ok(),
        "base: {base:?}; without retired key: {without_retired:?}; harness: {harness:?}"
    );
}

#[test]
fn config_settings_daemon_accepts_all_declared_user_keys() {
    // Keep retired fields here after removing them from the editor schema:
    // the daemon still reads files written by releases that declared them.
    let user: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/settings_wire/user_all_declared_keys.json"
    ))
    .unwrap();
    validated()
        .validate_layer(Layer::User, &user, &ValidationContext::new("aft", None))
        .expect("the daemon accepts the historical user settings inventory");
}

#[test]
fn config_settings_daemon_refuses_hidden_marks_inside_harness_maps() {
    let path = "/properties/harnesses/patternProperties/^.+$/properties/restrict_to_project_root";
    let mut declaration = settings_declaration();
    declaration.pointer_mut(path).unwrap()["x-ck-hidden"] = json!(true);
    let refusal = Schema::new(declaration)
        .err()
        .expect("forbidden hidden mark");
    assert_eq!(refusal.code, RefusalCode::SchemaInvalid);
    assert_eq!(refusal.path, path.strip_prefix("/properties").unwrap());
}

fn user_fixture(value: Value) -> crate::config_resolve::ConfigTier {
    crate::config_resolve::ConfigTier {
        tier: "user".into(),
        source: "settings fixture".into(),
        doc: value.to_string(),
    }
}

#[test]
fn formatter_schema_pattern_flags_every_non_nix_key() {
    fn find(node: &serde_json::Value, out: &mut Vec<String>) {
        match node {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    if key == "patternProperties" {
                        if let Some(pairs) = value.as_object() {
                            out.extend(pairs.keys().filter(|p| p.contains("(?!nix")).cloned());
                        }
                    }
                    find(value, out);
                }
            }
            serde_json::Value::Array(items) => items.iter().for_each(|i| find(i, out)),
            _ => {}
        }
    }
    let schema = editor_schema();
    let mut patterns = Vec::new();
    find(&schema, &mut patterns);
    assert_eq!(
        patterns.len(),
        2,
        "top-level and harness block: {patterns:?}"
    );
    for pattern in patterns {
        // JSON Schema patterns are ECMA-262: `regex` has no look-around, so
        // evaluate with a lookahead-capable engine. The pattern spells
        // end-of-input as `(?![\s\S])` so engines that let `$` match before a
        // final newline still agree that `nix\n` is flagged. Assert the
        // spelling too: fancy-regex's `$` is end-of-haystack-only, so a
        // revert to `$` would otherwise keep this test green.
        assert!(
            pattern.contains("(?![\\s\\S])"),
            "the pattern must spell end-of-input explicitly: {pattern}"
        );
        let re = fancy_regex::Regex::new(&pattern).expect("valid ECMA-style pattern");
        for flagged in ["rust", "rust\n", "x\u{2028}y", "nix ", "nix\n"] {
            assert!(
                re.is_match(flagged).unwrap(),
                "{flagged:?} must be flagged by {pattern}"
            );
        }
        assert!(
            !(re.is_match("nix").unwrap()),
            "nix must stay outside {pattern}"
        );
    }
}

#[test]
fn config_settings_editor_output_is_unchanged() {
    let mut bytes = serde_json::to_vec_pretty(&editor_schema()).unwrap();
    bytes.push(b'\n');
    assert!(bytes == include_bytes!("../../../../../assets/aft.schema.json"));
}

#[test]
fn config_settings_declaration_copy_is_current() {
    // The Settings part of docs/module/aft.md is generated from this copy.
    let mut bytes = serde_json::to_vec_pretty(&super::settings_declaration()).unwrap();
    bytes.push(b'\n');
    assert!(
        bytes == include_bytes!("../../../../../assets/aft.settings.json"),
        "assets/aft.settings.json is out of date. Run `cargo run -p agent-file-tools --example \
         aft-settings-schema -- --declaration > assets/aft.settings.json`, then \
         `python3 scripts/generate-module-page.py`."
    );
}

#[test]
fn config_settings_safety_defaults_match_balanced() {
    fn check(node: &Value, pointer: &str, differences: &mut Vec<String>) {
        if let Some(safety) = node.get("x-ck-safety") {
            let default = node.get("default");
            let balanced = safety.pointer("/balanced/value");
            if balanced.is_none() || default != balanced {
                differences.push(format!(
                    "{pointer}: declared default {default:?}, Balanced value {balanced:?}"
                ));
            }
        }
        match node {
            Value::Object(fields) => {
                for (key, child) in fields {
                    let segment = key.replace('~', "~0").replace('/', "~1");
                    check(child, &format!("{pointer}/{segment}"), differences);
                }
            }
            Value::Array(items) => {
                for (index, child) in items.iter().enumerate() {
                    check(child, &format!("{pointer}/{index}"), differences);
                }
            }
            _ => {}
        }
    }

    let mut differences = Vec::new();
    check(&settings_declaration(), "", &mut differences);
    assert!(differences.is_empty(), "{}", differences.join("\n"));
}

#[test]
fn config_settings_safety_marks_match_intent_and_survive_validation() {
    fn collect(node: &Value, pointer: &str, marks: &mut serde_json::Map<String, Value>) {
        if let Some(safety) = node.get("x-ck-safety") {
            marks.insert(
                pointer.into(),
                json!({
                    "x-ck-bound": node["x-ck-bound"],
                    "x-ck-ordering": node["x-ck-ordering"],
                    "x-ck-safety": safety,
                }),
            );
        }
        match node {
            Value::Object(fields) => {
                for (key, child) in fields {
                    let segment = key.replace('~', "~0").replace('/', "~1");
                    collect(child, &format!("{pointer}/{segment}"), marks);
                }
            }
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    collect(child, &format!("{pointer}/{i}"), marks);
                }
            }
            _ => {}
        }
    }

    let expected: Value = serde_json::from_str(include_str!(
        "../../../tests/fixtures/settings_wire/safety_marks.json"
    ))
    .expect("valid safety marks fixture");
    let declaration = settings_declaration();
    let validated = Schema::new(declaration.clone()).expect("Subconscious accepts safety marks");
    for (name, schema) in [
        ("declaration", &declaration),
        ("normalized declaration", validated.normalized()),
    ] {
        let mut marks = serde_json::Map::new();
        collect(schema, "", &mut marks);
        assert_eq!(Value::Object(marks), expected, "{name}");
    }
    let harness_outside = &declaration["properties"]["harnesses"]["patternProperties"][MAP_KEY]
        ["properties"]["file_access"]["properties"]["outside_project"];
    assert_eq!(harness_outside["x-ck-layers"], json!(["user"]));
    assert!(harness_outside.get("x-ck-ordering").is_none());
}

#[test]
fn config_settings_dependencies_validate_and_survive_normalization() {
    let declaration = settings_declaration();
    let schema = Schema::new(declaration.clone()).expect("Subconscious accepts dependency marks");
    for schema in [&declaration, schema.normalized()] {
        let fields = &schema["properties"];
        let remote = &fields["remote_exec"];
        assert_eq!(remote["x-ck-requires"], json!(["exec-remote/v1"]));
        assert_eq!(
            remote["properties"]["default_demand"]["x-ck-shown-when"],
            json!({"setting": "/remote_exec/enabled", "equals": true})
        );
        assert_eq!(
            fields["durability"]["properties"]["macos_full_sync"]["x-ck-platforms"],
            json!(["macos"])
        );

        let bash = &fields["bash"]["properties"];
        for (key, platforms) in [
            ("disclaim_privacy", json!(["macos"])),
            ("linux_scope", json!(["linux"])),
            ("linux_scope_max_runtime_secs", json!(["linux"])),
        ] {
            assert_eq!(bash[key]["x-ck-platforms"], platforms, "bash.{key}");
        }
        for (path, node) in [
            ("remote_exec", remote),
            ("bash.runon_env", &bash["runon_env"]),
            (
                "sandbox.write_allow",
                &fields["sandbox"]["properties"]["write_allow"],
            ),
        ] {
            assert!(node.is_object(), "missing setting: {path}");
            assert!(node.get("x-ck-platforms").is_none(), "{path}");
        }

        for (backend, values) in [
            (
                &fields["semantic"]["properties"]["backend"],
                ["fastembed", "openai_compatible", "ollama", "synapse"],
            ),
            (
                &fields["search"]["properties"]["rerank"]["properties"]["backend"],
                ["off", "onnx", "remote", "synapse"],
            ),
        ] {
            assert!(backend.get("x-ck-requires").is_none());
            let branches = backend["oneOf"].as_array().expect("titled backend choices");
            assert_eq!(branches.len(), values.len());
            for (branch, value) in branches.iter().zip(values) {
                assert_eq!(branch["const"], value);
                assert!(branch["title"].as_str().is_some_and(|s| !s.is_empty()));
                if value == "synapse" {
                    assert_eq!(branch["x-ck-requires"], json!(["local-embed-rerank/v1"]));
                } else {
                    assert!(branch.get("x-ck-requires").is_none(), "{value}");
                }
            }
        }
    }
}

#[test]
fn config_settings_protected_folders_are_a_bounded_user_setting() {
    let declaration = settings_declaration();
    let setting = &declaration["properties"]["sandbox"]["properties"]["write_deny"];
    assert_eq!(setting["title"], "Extra protected folders");
    assert_eq!(setting["description"], "List more absolute folders that sandboxed commands may not change. The project itself and folders that you approved stay writable.");
    assert_eq!(setting["default"], json!([]));
    assert_eq!(setting["x-ck-layers"], json!(["user"]));
    assert_eq!(setting["x-ck-apply"], "live");
    assert_eq!(setting["maxItems"], 64);

    let schema = validated();
    let context = ValidationContext::new("aft", Some("project".into()));
    let user = json!({"sandbox": {"write_deny": ["~/code"]}});
    schema
        .validate_layer(Layer::User, &user, &context)
        .expect("the user may protect folders");
    assert!(schema
        .validate_layer(Layer::Project, &user, &context)
        .is_err());
    let long = json!({"sandbox": {"write_deny": vec!["/p"; 65]}});
    let refusal = schema
        .validate_layer(Layer::User, &long, &context)
        .unwrap_err();
    assert_eq!(refusal.path, "/sandbox/write_deny");
}

#[test]
fn config_settings_provider_api_keys_apply_live() {
    let declaration = settings_declaration();
    for path in ["/semantic/api_key", "/search/rerank/api_key"] {
        let schema_path = format!("{}/x-ck-apply", path.replace('/', "/properties/"));
        assert_eq!(declaration.pointer(&schema_path), Some(&json!("live")));
    }
}

#[test]
fn config_settings_index_switches_apply_to_new_sessions() {
    let schema = validated();
    let declaration = settings_declaration();
    for (name, served) in [
        ("declaration", &declaration),
        ("normalized declaration", schema.normalized()),
    ] {
        let indexes = served["properties"]["indexes"]["properties"]
            .as_object()
            .unwrap();
        assert_eq!(indexes.len(), 3);
        for (key, setting) in indexes {
            assert_eq!(setting["x-ck-apply"], "new_sessions", "{key} in the {name}");
            assert!(restart_required(&format!("indexes.{key}")), "{key}");
        }
    }
}

#[test]
fn config_settings_standing_roots_apply_live_only_to_the_user_view() {
    let declaration = settings_declaration();
    let roots = &declaration["properties"]["index"]["properties"]["roots"];
    assert_eq!(roots["x-ck-apply"], "live");
    assert_eq!(roots["x-ck-layers"], json!(["user"]));
    assert!(restart_required("index.roots"));
}

#[test]
fn config_settings_editor_keeps_plugin_preferences() {
    let editor = editor_schema();
    for path in PLUGIN_ONLY_KEYS.iter().copied().chain([
        "bridge.request_timeout_ms",
        "pi.tool_presentation",
        "pi.external_access_ask",
    ]) {
        let pointer = format!("/properties/{}", path.replace('.', "/properties/"));
        assert!(editor.pointer(&pointer).is_some(), "{path}");
    }
}

#[test]
fn config_settings_hides_plugin_only_settings_but_accepts_their_values() {
    let schema = validated();
    let declaration = settings_declaration();
    for path in PLUGIN_ONLY_KEYS.iter().chain(STACK_HIDDEN_SETTINGS) {
        let pointer = format!("/properties/{}", path.replace('.', "/properties/"));
        for (name, served) in [
            ("declaration", &declaration),
            ("normalized declaration", schema.normalized()),
        ] {
            let node = served
                .pointer(&pointer)
                .unwrap_or_else(|| panic!("{path} is declared in the {name}"));
            assert_eq!(node["x-ck-hidden"], true, "{path} in the {name}");
            assert!(node.get("x-ck-level").is_none(), "{path} in the {name}");
        }
    }
    // The mark sits on the map itself; the daemon refuses marks inside it.
    let overrides = &declaration["properties"]["harnesses"]["patternProperties"][MAP_KEY];
    assert!(overrides.get("x-ck-hidden").is_none());

    // A settings file shared with the plugins still validates unchanged.
    let user = json!({
        "$schema": "https://example.invalid/aft.schema.json",
        "auto_update": false,
        "configure_warnings_delivery": "chat",
        "bridge": {"request_timeout_ms": 1000},
        "pi": {"tool_presentation": "top_level", "external_access_ask": true},
        "bash": {
            "powershell_tool": true, "host_fallback": false,
            "subagent_background": true, "detach_on_user_message": false
        },
        "subc": {"connection_file": "/mock/subc-connection.json", "client_reaper": false},
        "disabled_tools": ["aft_delete", "aft_move", "read"],
        "harnesses": {"opencode": {
            "edit_mode": "hashline",
            "bash": {"subagent_background": false, "env": {"EXAMPLE": "example"}},
            "pi": {"external_access_ask": false},
            "disabled_tools": []
        }}
    });
    let context = ValidationContext::new("aft", None);
    schema
        .validate_layer(Layer::User, &user, &context)
        .expect("the daemon accepts plugin-only settings");
    let effective = schema
        .review_tuple(&[LayerValue::new(Layer::User, user.clone())], &context)
        .unwrap()
        .effective;
    for pointer in [
        "/subc/connection_file",
        "/harnesses/opencode",
        "/pi",
        "/bridge",
        "/disabled_tools",
    ] {
        assert_eq!(
            effective.pointer(pointer),
            user.pointer(pointer),
            "{pointer}"
        );
    }
}

#[test]
fn config_settings_shows_sign_in_switch_as_user_only_opt_in() {
    let schema = validated();
    let declaration = settings_declaration();
    for served in [&declaration, schema.normalized()] {
        let sign_ins = &served["properties"]["secrets"];
        let cards = &sign_ins["properties"]["local"];
        let toggle = &cards["properties"]["enabled"];
        for (node, title) in [
            (sign_ins, "Sign-ins"),
            (cards, "Sign-in cards"),
            (toggle, "Ask before a Fonso's command uses your sign-ins"),
        ] {
            assert_ne!(node["x-ck-hidden"], true, "{title}");
            assert_eq!(node["title"], title);
            assert_eq!(node["x-ck-level"], "expert", "{title}");
            assert_eq!(node["x-ck-layers"], json!(["user"]), "{title}");
            assert!(node.get("x-ck-guards").is_none(), "{title}");
            assert!(node.get("x-ck-safety").is_none(), "{title}");
        }
        assert_eq!(toggle["description"], "When a command needs your password for sudo, your SSH key or your Git login, a card asks you. The command uses it, and the Fonso never sees it. On Windows there is no card for sudo. If the sandbox is off, a command can also use your SSH keys without a card.");
        assert_eq!(toggle["type"], "boolean");
        assert_eq!(toggle["default"], false);
        assert_eq!(toggle["x-ck-apply"], "module_restart");
    }

    let opt_in = json!({"secrets": {"local": {"enabled": true}}});
    let context = ValidationContext::new("aft", None);
    schema
        .validate_layer(Layer::User, &opt_in, &context)
        .expect("the user can turn on sign-in cards");
    for layer in [Layer::Workspace, Layer::Project] {
        assert!(schema.validate_layer(layer, &opt_in, &context).is_err());
    }
    assert!(schema
        .validate_layer(
            Layer::User,
            &json!({"harnesses": {"opencode": opt_in}}),
            &context,
        )
        .is_err());
}

#[test]
fn config_settings_visible_stack_settings_have_levels() {
    fn walk(node: &Value, parent: &str, counts: &mut [usize; 3]) {
        if node["type"] != "object" || node.get("oneOf").is_some() || node["x-ck-kind"] == "json" {
            return;
        }
        if let Some(fields) = node["properties"].as_object() {
            for (key, field) in fields {
                let path = if parent.is_empty() {
                    key.clone()
                } else {
                    format!("{parent}.{key}")
                };
                if PLUGIN_ONLY_KEYS.contains(&path.as_str()) || field["x-ck-hidden"] == true {
                    continue;
                }
                let index = match field["x-ck-level"].as_str() {
                    Some("simple") => 0,
                    Some("advanced") => 1,
                    Some("expert") => 2,
                    _ => panic!("missing or invalid level: {path}"),
                };
                counts[index] += 1;
                walk(field, &path, counts);
            }
        }
    }

    let schema = validated();
    let mut counts = [0; 3];
    walk(schema.normalized(), "", &mut counts);
    assert_eq!(counts, [17, 80, 33]);

    for (path, expected) in [
        ("documents/properties/scans", "simple"),
        ("indexes", "simple"),
        ("indexes/properties/semantic", "simple"),
        ("shell/properties/env_provider", "advanced"),
        ("semantic/properties/api_key", "advanced"),
        ("search/properties/rerank/properties/api_key", "advanced"),
        ("lsp/properties/auto_install", "advanced"),
        ("lsp/properties/grace_days", "expert"),
        ("lsp/properties/versions", "expert"),
    ] {
        assert_eq!(
            schema
                .normalized()
                .pointer(&format!("/properties/{path}/x-ck-level")),
            Some(&json!(expected)),
            "{path}"
        );
    }
}

#[test]
fn config_settings_all_declared_properties_have_titles() {
    fn walk(node: &Value, path: &str) {
        if let Some(properties) = node.get("properties").and_then(Value::as_object) {
            for (key, child) in properties {
                let child_path = format!("{path}/{key}");
                // The cache choice discriminator is internal to a single JSON setting.
                if !(path.starts_with("/storage/cache_dir/choice") && key == "kind") {
                    assert!(
                        child
                            .get("title")
                            .and_then(Value::as_str)
                            .is_some_and(|s| !s.is_empty()),
                        "missing title: {child_path}"
                    );
                }
                walk(child, &child_path);
            }
        }
        if let Some(child) = node.get("items") {
            walk(child, &format!("{path}/*"));
        }
        if let Some(child) = node.pointer("/patternProperties/^.+$") {
            walk(child, &format!("{path}/*"));
        }
        if let Some(branches) = node.get("oneOf").and_then(Value::as_array) {
            for branch in branches {
                walk(branch, &format!("{path}/choice"));
            }
        }
    }
    walk(&settings_declaration(), "");
}

#[test]
fn config_settings_approved_titles_and_harness_copies() {
    let declaration = settings_declaration();
    for (pointer, title) in [
        ("/properties/$schema/title", "Editor schema address"),
        ("/properties/github/title", "GitHub"),
        (
            "/properties/bash/properties/worker_wait_max_ms/title",
            "Longest wait of a worker (milliseconds)",
        ),
        (
            "/properties/index/properties/roots/items/properties/path/title",
            "Folder",
        ),
        (
            "/properties/lsp/properties/servers/patternProperties/^.+$/properties/binary/title",
            "Command",
        ),
        (
            "/properties/storage/properties/cache_dir/oneOf/2/title",
            "Separate folder",
        ),
        ("/properties/edit_mode/oneOf/0/title", "Find and replace"),
        ("/properties/edit_mode/oneOf/1/title", "Tagged lines"),
        (
            "/properties/configure_warnings_delivery/oneOf/0/title",
            "Pop-up notice",
        ),
        (
            "/properties/configure_warnings_delivery/oneOf/1/title",
            "Log file only",
        ),
        (
            "/properties/configure_warnings_delivery/oneOf/2/title",
            "Message in the chat",
        ),
    ] {
        assert_eq!(
            declaration.pointer(pointer),
            Some(&json!(title)),
            "{pointer}"
        );
    }
    fn compare(base: &Value, harness: &Value, path: &str) {
        if let Some(properties) = harness.get("properties").and_then(Value::as_object) {
            for (key, child) in properties {
                let original = &base["properties"][key];
                assert_eq!(child.get("title"), original.get("title"), "{path}/{key}");
                compare(original, child, &format!("{path}/{key}"));
            }
        }
        for key in ["items", "patternProperties"] {
            if let Some(child) = harness.get(key) {
                compare(&base[key], child, &format!("{path}/{key}"));
            }
        }
        if let Some(child) = harness.pointer("/patternProperties/^.+$") {
            compare(
                &base["patternProperties"][MAP_KEY],
                child,
                &format!("{path}/*"),
            );
        }
    }
    compare(
        &declaration,
        &declaration["properties"]["harnesses"]["patternProperties"][MAP_KEY],
        "harnesses/*",
    );
}

#[test]
fn config_settings_local_history_is_live_and_user_only() {
    let schema = super::settings_declaration();
    let setting = &schema["properties"]["backup"]["properties"]["enabled"];
    assert_eq!(setting["title"], "Local history");
    assert_eq!(setting["description"], "Save earlier versions of files so a Fonso can undo changes or restore a checkpoint. Turning this off stops new copies. It does not delete earlier ones. Changes made while it is off cannot be undone with AFT.");
    assert_eq!(setting["default"], true);
    assert_eq!(setting["x-ck-layers"], json!(["user"]));
    assert_eq!(setting["x-ck-apply"], "live");
    let depth = &schema["properties"]["backup"]["properties"]["max_depth"];
    assert_eq!(depth["x-ck-apply"], "module_restart");
}

#[test]
fn config_settings_served_group_titles_and_descriptions() {
    let schema = validated();
    let groups = schema.normalized()["properties"].as_object().unwrap();
    for (name, group) in groups {
        if let Some(title) = titles::title(name) {
            assert_eq!(group["title"], title, "{name}");
        }
    }
    for (name, title, description) in [
        (
            "backup",
            "Undo and local history",
            "Set how AFT keeps earlier versions of the files that agents change.",
        ),
        (
            "idle",
            "Idle cleanup",
            "Set how long AFT keeps index data for folders and checkouts that no chat is using.",
        ),
        (
            "git",
            "Git",
            "Choose how commits that agents make name a co-author.",
        ),
        (
            "pi",
            "Pi and OMP",
            "Settings that apply only to the Pi and OMP agent apps.",
        ),
        (
            "sandbox",
            "Command sandbox",
            "Choose how strictly AFT limits what agent shell commands can read and write.",
        ),
        (
            "lsp",
            "Language servers",
            "Set up the language servers that check code for errors.",
        ),
        (
            "semantic",
            "Search by meaning",
            "Choose the service that powers search by meaning, and how AFT connects to it.",
        ),
    ] {
        assert_eq!(
            (
                groups[name]["title"].as_str(),
                groups[name]["description"].as_str()
            ),
            (Some(title), Some(description)),
            "{name}"
        );
    }
}

#[test]
fn config_settings_cache_dir_is_json_with_one_full_description() {
    const CACHE_DIR: &str = "/properties/storage/properties/cache_dir";
    let editor = editor_schema();
    let editor_cache_dir = editor.pointer(CACHE_DIR).unwrap();
    let declaration = settings_declaration();
    let cache_dir = declaration.pointer(CACHE_DIR).unwrap();
    assert_eq!(cache_dir["x-ck-kind"], "json");
    assert_eq!(cache_dir["description"], editor_cache_dir["description"]);
    let description = serde_json::to_string(&editor_cache_dir["description"]).unwrap();
    let serialized = serde_json::to_string(cache_dir).unwrap();
    assert_eq!(serialized.matches(description.as_str()).count(), 1);
    let choices = cache_dir["oneOf"].as_array().unwrap();
    for branch in choices {
        assert_eq!(branch["additionalProperties"], false);
    }
    for (kind, help) in [
        ("default", "AFT's default place for disk caches."),
        ("main_disk", "Keep disk caches inside AFT's storage folder."),
        (
            "dir",
            "Keep disk caches in a folder you choose, for example on another drive.",
        ),
    ] {
        let choice = choices
            .iter()
            .find(|choice| choice["properties"]["kind"]["const"] == kind)
            .unwrap();
        assert_eq!(choice["description"], help, "{kind}");
        if kind == "dir" {
            assert_eq!(
                choice["properties"]["path"]["description"],
                "Absolute path of an existing folder. ~ means your home folder."
            );
        }
    }
    Schema::new(declaration).expect("valid Subconscious vocabulary");
}

fn annotations(node: &Value, path: &str, found: &mut BTreeSet<(String, String)>) {
    for keyword in ["description", "markdownDescription"] {
        if let Some(text) = node.get(keyword).and_then(Value::as_str) {
            let text = text
                .strip_suffix(layers::NEXT_SESSION)
                .map_or(text, str::trim_end);
            found.insert((format!("{path}/{keyword}"), text.to_owned()));
        }
    }
    if let Some(properties) = node.get("properties").and_then(Value::as_object) {
        for (key, child) in properties {
            annotations(child, &format!("{path}/{key}"), found);
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = node.get(key) {
            annotations(child, &format!("{path}/*"), found);
        }
    }
    if let Some(child) = node.pointer("/patternProperties/^.+$") {
        annotations(child, &format!("{path}/*"), found);
    }
    if let Some(branches) = node.get("oneOf").and_then(Value::as_array) {
        for branch in branches {
            annotations(branch, path, found);
        }
    }
}

#[test]
fn config_settings_preserves_existing_descriptions_word_for_word() {
    let editor = editor_schema();
    let declaration = settings_declaration();
    let mut expected = BTreeSet::new();
    let mut actual = BTreeSet::new();
    annotations(&editor, "", &mut expected);
    annotations(&declaration, "", &mut actual);
    assert!(expected.len() >= 200);
    for (path, text) in expected {
        // The editor retains every suggestion; only managed per-harness
        // settings are repeated in the declaration.
        if let Some(harness_path) = path.strip_prefix("/harnesses/*/") {
            let block = &declaration["properties"]["harnesses"]["patternProperties"][MAP_KEY];
            let nodes: Vec<_> = harness_path.split('/').collect();
            if !nodes[..nodes.len() - 1]
                .iter()
                .try_fold(block, |node, key| {
                    if *key == "*" {
                        node.get("items")
                            .or_else(|| node.pointer("/patternProperties/^.+$"))
                    } else {
                        node.get("properties")?.get(key)
                    }
                })
                .is_some()
            {
                continue;
            }
        }
        // The Settings page words these settings in its own text, checked by
        // `config_settings_page_descriptions_and_choice_names`.
        if page::DESCRIPTIONS
            .iter()
            .any(|(setting, _)| path == format!("/{}/description", setting.replace('.', "/")))
        {
            continue;
        }
        assert!(
            actual.contains(&(path.clone(), text)),
            "description drift at {path}"
        );
    }
}

#[test]
fn config_settings_subconscious_defaults_match_ungated_resolution() {
    use crate::config_resolve::{resolve_config_for_mode, ConfigMode};
    let schema = validated();
    let context = ValidationContext::default();
    let tuple = schema.review_tuple(&[], &context).unwrap();
    assert_eq!(tuple.sources["/sandbox/profile/head"], Layer::Default);
    let mut effective = tuple.effective;
    assert!(effective.get("memory").is_none());
    assert!(effective.pointer("/shell/env_provider").is_none());
    assert!(effective.pointer("/semantic/model").is_none());
    assert_eq!(effective["semantic"]["backend"], "synapse");
    assert_eq!(effective["search"]["rerank"]["backend"], "synapse");
    assert!(effective.get("harnesses").is_none());
    assert_eq!(
        effective["storage"]["cache_dir"],
        json!({"kind": "default"})
    );
    // A daemon review labels the declared default; AFT applies it only on a
    // route that can ask the person to approve a command outside the sandbox.
    assert_eq!(
        effective["sandbox"]["profile"]
            .as_object_mut()
            .unwrap()
            .remove("head"),
        Some(json!("credentials"))
    );
    let tier = user_fixture(effective);
    let resolved = resolve_config_for_mode(&[tier], None, ConfigMode::Subc(None));
    assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
    assert!(resolved.config.semantic.model.is_empty());
    let empty = resolve_config_for_mode(&[], None, ConfigMode::Subc(None));
    assert_eq!(json!(resolved.config), json!(empty.config));
}

#[test]
fn config_settings_optional_fields_remain_absent_and_maps_are_typed() {
    let schema = validated();
    let context = ValidationContext::default();
    let value = json!({"lsp": {"servers": {"rust-analyzer": {"args": ["--example"]}}}});
    let effective = schema
        .review_tuple(&[LayerValue::new(Layer::User, value)], &context)
        .unwrap()
        .effective;
    assert_eq!(
        effective["lsp"]["servers"]["rust-analyzer"],
        json!({"args": ["--example"]})
    );
    let entry = &schema.normalized()["properties"]["lsp"]["properties"]["servers"]
        ["patternProperties"][MAP_KEY]["properties"];
    for (key, field) in entry.as_object().unwrap() {
        assert!(field.get("default").is_none(), "{key}");
        assert_eq!(field["x-ck-required"], false, "{key}");
        assert_eq!(field["x-ck-apply"], "module_restart", "{key}");
    }
    for value in [
        json!({"formatter":{"rust":true}}),
        json!({"formatter":{"":"rustfmt"}}),
    ] {
        assert!(schema
            .validate_layer(Layer::User, &value, &context)
            .is_err());
    }
    assert!(schema
        .validate_layer(Layer::Project, &json!({"format_on_edit":true}), &context)
        .is_ok());
}

#[test]
fn config_settings_layer_policy_golden() {
    fn walk(node: &Value, path: &str, output: &mut std::collections::BTreeMap<String, String>) {
        let layers = &node["x-ck-layers"];
        let user_only = layers == &json!(["user"]);
        let rule = match node["x-ck-bound"].as_str() {
            Some(kind) if user_only => {
                assert!(node.get("x-ck-safety").is_some(), "{path}");
                format!("user {kind} {}", node["x-ck-ordering"])
            }
            Some(kind) => format!("{kind} {}", node["x-ck-ordering"]),
            None if user_only => "user".into(),
            None => "all".into(),
        };
        if !user_only {
            assert_eq!(layers, &json!(["user", "workspace", "project"]), "{path}");
        }
        output.insert(path.to_owned(), rule);
        if let Some(properties) = node["properties"].as_object() {
            for (name, child) in properties {
                walk(child, &format!("{path}/{name}"), output);
            }
        }
        for child in [node.get("items"), node.pointer("/patternProperties/^.+$")]
            .into_iter()
            .flatten()
        {
            walk(child, &format!("{path}/*"), output);
        }
    }
    let mut policy = std::collections::BTreeMap::new();
    let declaration = settings_declaration();
    walk(&declaration, "", &mut policy);
    for (path, rule) in &policy {
        if let Some(path) = path.strip_prefix("/harnesses/*/") {
            let top = &policy[&format!("/{path}")];
            // User-only bounds compare safety levels at the top level, not harness overrides.
            let expected = if top.starts_with("user raise_only ") {
                "user"
            } else {
                top.as_str()
            };
            assert_eq!(rule, expected, "{path}");
        }
    }
    let actual: String = policy
        .into_iter()
        .filter(|(path, _)| !path.starts_with("/harnesses/*/"))
        .map(|(path, rule)| format!("{path}: {rule}\n"))
        .collect();
    assert_eq!(
        actual,
        include_str!("../../../tests/fixtures/settings_wire/layers.golden")
    );
    validated();
}

#[test]
fn config_settings_text_overrides_are_hidden_live_and_user_only() {
    let schema = validated();
    let dev = &schema.normalized()["properties"]["dev"];
    let field = &dev["properties"]["text_overrides"];
    assert_eq!(dev["x-ck-hidden"], true);
    assert_eq!(field["x-ck-hidden"], true);
    assert_eq!(field["x-ck-apply"], "live");
    assert!(field.get("x-ck-level").is_none());
    let value = json!({"dev": {"text_overrides": {"": "must reach AFT to be reported invalid", "short": "/srv/bench/short.json"}}});
    let context = ValidationContext::default();
    assert!(schema.validate_layer(Layer::User, &value, &context).is_ok());
    for layer in [Layer::Workspace, Layer::Project] {
        assert!(schema.validate_layer(layer, &value, &context).is_err());
    }
}

#[test]
fn gh_shim_declares_no_default_because_unset_is_a_state_of_its_own() {
    let declaration = settings_declaration();
    let shim = &declaration["properties"]["github"]["properties"]["shim"];
    assert!(shim.get("default").is_none(), "{shim}");
}

#[test]
fn config_settings_github_bots_explains_all_three_states() {
    let schema = validated();
    let bots = &schema.normalized()["properties"]["github"]["properties"]["shim"];
    assert_eq!(bots["title"], "GitHub bots");
    assert_eq!(bots["description"], "Not set: agents write on GitHub as a bot wherever one is connected, and use gh as usual everywhere else. On: they can write only where a bot is connected. Off: they always use your own sign-in.");
}

#[test]
fn gh_shim_settings_declaration_applies_live() {
    let declaration = settings_declaration();
    let github = &declaration["properties"]["github"]["properties"];
    assert_eq!(github["shim"]["x-ck-apply"], "live");
    assert_eq!(github["read"]["x-ck-apply"], "module_restart");
    assert_eq!(github["write"]["x-ck-apply"], "module_restart");
}

#[test]
fn outside_project_declaration_is_simple_live_and_user_only() {
    let schema = validated();
    let fields = &schema.normalized()["properties"];
    let outside = &fields["file_access"]["properties"]["outside_project"];
    assert_eq!(fields["file_access"]["title"], "File access");
    assert_eq!(outside["title"], "Access outside the project");
    assert_eq!(outside["default"], "ask_to_change");
    assert_eq!(outside["x-ck-level"], "simple");
    assert_eq!(outside["x-ck-apply"], "live");
    assert_eq!(outside["x-ck-layers"], json!(["user"]));
    let legacy = &fields["restrict_to_project_root"];
    assert_eq!(legacy["x-ck-hidden"], true);
    let harness_legacy = &fields["harnesses"]["patternProperties"][MAP_KEY]["properties"]
        ["restrict_to_project_root"];
    assert!(harness_legacy.get("x-ck-hidden").is_none());
    for legacy in [legacy, harness_legacy] {
        assert_eq!(legacy["x-ck-layers"], json!(["user"]));
        assert!(legacy.get("default").is_none());
    }

    let context = ValidationContext::default();
    for setting in ["allow", "ask_to_change", "ask", "refuse"] {
        for value in [
            json!({"file_access": {"outside_project": setting}}),
            json!({"harnesses": {"opencode": {"file_access": {"outside_project": setting}}}}),
        ] {
            assert!(
                schema.validate_layer(Layer::User, &value, &context).is_ok(),
                "{value}"
            );
            assert!(
                schema
                    .validate_layer(Layer::Project, &value, &context)
                    .is_err(),
                "{value}"
            );
        }
    }
}

#[test]
fn project_filters_declaration_is_advanced_live_and_user_only() {
    let schema = validated();
    let fields = &schema.normalized()["properties"]["bash"]["properties"];
    let setting = &fields["project_filters"];
    assert_eq!(setting["title"], "Project output filters");
    assert_eq!(setting["description"], "Choose whether AFT uses every project's own output filters, even if you haven't approved that project's settings. This setting has no effect when Bash output compression is off.");
    assert_eq!(setting["default"], "trusted_only");
    assert_eq!(setting["x-ck-level"], "advanced");
    assert_eq!(setting["x-ck-apply"], "live");
    assert_eq!(setting["x-ck-layers"], json!(["user"]));

    let context = ValidationContext::default();
    for (policy, compress) in [("always", false), ("trusted_only", true)] {
        let value = json!({"bash": {"project_filters": policy, "compress": compress}});
        assert!(schema.validate_layer(Layer::User, &value, &context).is_ok());
        for layer in [Layer::Workspace, Layer::Project] {
            assert!(schema.validate_layer(layer, &value, &context).is_err());
        }
    }
    for value in [
        json!({"bash": {"project_filters": "unknown"}}),
        json!({"bash": {"compress": {"project_filters": "always"}}}),
        json!({"harnesses": {"opencode": {"bash": {"project_filters": "always"}}}}),
    ] {
        assert!(
            schema
                .validate_layer(Layer::User, &value, &context)
                .is_err(),
            "{value}"
        );
    }
}

#[test]
fn command_priority_declaration_is_live_and_user_only() {
    let schema = validated();
    let setting = &schema.normalized()["properties"]["bash"]["properties"]["priority"];
    assert_eq!(setting["title"], "Priority of commands and indexing");
    let editor = editor_schema();
    let editor_setting = &editor["properties"]["bash"]["properties"]["priority"];
    assert_eq!(editor_setting["title"], setting["title"]);
    assert_eq!(editor_setting["description"], setting["description"]);
    assert_eq!(setting["default"], "normal");
    assert_eq!(setting["x-ck-apply"], "live");
    assert_eq!(setting["x-ck-layers"], json!(["user"]));
    let context = ValidationContext::default();
    for priority in ["low", "normal"] {
        let value = json!({"bash": {"priority": priority}});
        assert!(schema.validate_layer(Layer::User, &value, &context).is_ok());
        for layer in [Layer::Workspace, Layer::Project] {
            assert!(schema.validate_layer(layer, &value, &context).is_err());
        }
    }
    let unknown = json!({"bash": {"priority": "high"}});
    let result = schema.validate_layer(Layer::User, &unknown, &context);
    assert!(result.is_err());
}

#[test]
fn config_settings_sandbox_close_cortexkit_data_is_live_and_raise_only() {
    let schema = validated();
    let fields = &schema.normalized()["properties"];
    let setting = &fields["sandbox"]["properties"]["close_cortexkit_data"];
    assert_eq!(
        setting["title"],
        "Keep file tools out of the CortexKit data folder"
    );
    assert_eq!(setting["description"], "When on, file tools refuse every path in the CortexKit data folder. An agent can still read its own command output, worker checkouts and the staging folder.");
    assert_eq!(setting["type"], "boolean");
    assert_eq!(setting["default"], false);
    assert_eq!(setting["x-ck-level"], "advanced");
    assert_eq!(setting["x-ck-apply"], "live");
    assert_eq!(setting["x-ck-bound"], "raise_only");
    assert_eq!(setting["x-ck-ordering"], json!([false, true]));
    let context = ValidationContext::default();
    let close = json!({"sandbox": {"close_cortexkit_data": true}});
    for layer in [Layer::User, Layer::Project] {
        assert!(schema.validate_layer(layer, &close, &context).is_ok());
    }
    assert!(
        fields["harnesses"]["patternProperties"][MAP_KEY]["properties"]["sandbox"]["properties"]
            .get("close_cortexkit_data")
            .is_none()
    );
}

#[test]
fn sandbox_escape_declaration_is_advanced_live_and_user_only() {
    let schema = validated();
    let fields = &schema.normalized()["properties"];
    let setting = &fields["sandbox"]["properties"]["escape"];
    assert_eq!(setting["title"], "Commands outside the sandbox");
    assert_eq!(setting["description"], "Choose whether a Fonso needs your approval to run a command outside its sandbox. Workers always need it, except for programs that you always allow in this project.");
    assert_eq!(
        setting["oneOf"],
        json!([{"const": "allow", "title": "Allow"}, {"const": "ask", "title": "Ask me"}])
    );
    assert_eq!(setting["default"], "ask");
    assert_eq!(setting["x-ck-level"], "advanced");
    assert_eq!(setting["x-ck-apply"], "live");
    assert_eq!(setting["x-ck-layers"], json!(["user"]));
    assert!(
        fields["harnesses"]["patternProperties"][MAP_KEY]["properties"]["sandbox"]["properties"]
            .get("escape")
            .is_none()
    );

    let context = ValidationContext::default();
    for mode in ["allow", "ask"] {
        let value = json!({"sandbox": {"escape": mode}});
        assert!(schema.validate_layer(Layer::User, &value, &context).is_ok());
        for layer in [Layer::Workspace, Layer::Project] {
            assert!(schema.validate_layer(layer, &value, &context).is_err());
        }
    }
}

#[test]
fn sandbox_programs_declaration_uses_approved_copy() {
    let schema = validated();
    let programs = &schema.normalized()["properties"]["sandbox"]["properties"]["programs"];
    assert_ne!(programs["x-ck-hidden"], true);
    assert_eq!(programs["title"], "Programs that ask before they start");
    assert_eq!(programs["description"], "These programs use your logins or work outside the sandbox. When a Fonso's command starts one, you're asked. Add your own programs, or let one run inside the sandbox without a question.");
    let choices = &programs["patternProperties"][crate::config_resolve::SANDBOX_PROGRAM_NAME];
    assert_eq!(
        choices["oneOf"],
        json!([
            {"const": "ask", "title": "Ask me"},
            {"const": "inside", "title": "Run inside the sandbox"}
        ])
    );
}

#[test]
fn sandbox_programs_declaration_is_live_user_only_and_guarded() {
    let schema = validated();
    let sandbox = &schema.normalized()["properties"]["sandbox"]["properties"];
    let programs = &sandbox["programs"];
    // Settings shows rows with a menu only for a map in exactly this form.
    assert!(programs.get("x-ck-kind").is_none());
    assert!(programs.get("additionalProperties").is_none());
    assert_eq!(programs["patternProperties"].as_object().unwrap().len(), 1);
    assert_eq!(programs["x-ck-apply"], "live");
    assert_eq!(programs["x-ck-layers"], json!(["user"]));
    assert!(!schema.is_ordinary("/sandbox/programs"));

    let context = ValidationContext::default();
    let value =
        json!({"sandbox": {"programs": {"acme-tool_2.0+build": "ask", "docker": "inside"}}});
    assert!(schema.validate_layer(Layer::User, &value, &context).is_ok());
    let before = json!({"sandbox": {"programs": {"docker": "ask"}}});
    assert_eq!(schema.without_ordinary_changes(&before, &value), value);
    assert_eq!(schema.without_ordinary_changes(&value, &before), before);
    for layer in [Layer::Workspace, Layer::Project] {
        assert!(schema.validate_layer(layer, &value, &context).is_err());
    }
    assert!(schema
        .validate_layer(
            Layer::User,
            &json!({"harnesses": {"opencode": value}}),
            &context,
        )
        .is_err());

    for programs in [
        json!({"docker": "allow"}),
        json!({"bin/custom": "ask"}),
        json!({"tool\n": "ask"}),
        json!({"": "ask"}),
        json!({("a".repeat(65)): "ask"}),
    ] {
        let value = json!({"sandbox": {"programs": programs}});
        assert!(
            schema
                .validate_layer(Layer::User, &value, &context)
                .is_err(),
            "{value}"
        );
    }
}

#[test]
fn config_settings_bash_filters_have_one_row_pattern_in_both_files() {
    let schema = validated();
    let filters = &schema.normalized()["properties"]["bash"]["properties"]["filters"];
    assert_eq!(filters["patternProperties"].as_object().unwrap().len(), 1);
    assert!(filters.get("maxProperties").is_none());
    let settings = json!({"bash":{"filters":{
        "acme-tool": {"filter":{"matches":["acme-tool"]},"strip":{"patterns":["["]},"cap":{"max_lines":5}},
        "other": {"shortcircuit":{"when":"^Done$","replacement":"Done"}}
    }}});
    for layer in [Layer::User, Layer::Workspace, Layer::Project] {
        schema
            .validate_layer(layer, &settings, &ValidationContext::default())
            .unwrap();
    }
}

#[test]
fn sandbox_worker_escape_route_declaration_names_both_choices() {
    let schema = validated();
    let fields = &schema.normalized()["properties"];
    let setting = &fields["sandbox"]["properties"]["worker_escape_route"];
    assert_eq!(
        setting["title"],
        "Worker requests to run outside the sandbox"
    );
    assert_eq!(setting["description"], "Who first sees a worker's request to run one command outside its sandbox. \"Ask the worker's Fonso\" sends it to the Fonso that started the worker when that Fonso's sandbox is looser than the worker's. The Fonso can run the command itself, decline, or pass the request to you, but it can never approve it. Otherwise the request comes to you. A project can choose \"Ask you\" but not \"Ask the worker's Fonso\".");
    assert_eq!(
        setting["oneOf"],
        json!([
            {"const": "person", "title": "Ask you"},
            {"const": "head", "title": "Ask the worker's Fonso"},
        ])
    );
    assert_eq!(setting["default"], "person");
    assert_eq!(setting["x-ck-level"], "advanced");
    assert_eq!(setting["x-ck-apply"], "live");
    assert_eq!(
        setting["x-ck-layers"],
        json!(["user", "workspace", "project"])
    );
    assert_eq!(setting["x-ck-bound"], "raise_only");
    assert_eq!(setting["x-ck-ordering"], json!(["head", "person"]));
    assert!(
        fields["harnesses"]["patternProperties"][MAP_KEY]["properties"]["sandbox"]["properties"]
            .get("worker_escape_route")
            .is_none()
    );
    let context = ValidationContext::default();
    for route in ["person", "head"] {
        let value = json!({"sandbox": {"worker_escape_route": route}});
        assert!(schema.validate_layer(Layer::User, &value, &context).is_ok());
    }
    let person = json!({"sandbox": {"worker_escape_route": "person"}});
    assert!(schema
        .validate_layer(Layer::Project, &person, &context)
        .is_ok());
}

#[test]
fn card_check_stays_declared_but_hidden_for_files_that_have_it() {
    use crate::config_resolve::{resolve_config_for_mode, ConfigMode};
    let schema = validated();
    let section = &schema.normalized()["properties"]["approvals"];
    let check = &section["properties"]["card_check"];
    assert_eq!(section["title"], "Approvals");
    assert_eq!(section["description"], "Settings for AFT approval cards.");
    assert_eq!(check["title"], "Verify it's you for approvals");
    assert_eq!(check["description"], "Choose whether you verify it's you when you approve file access, a Bash command, a folder request from another computer, or a request to leave the sandbox. This setting does not change prompts from your coding app or approvals for secrets.");
    assert_eq!(check["default"], "tap");
    for node in [section, check] {
        assert_eq!(node["x-ck-hidden"], true);
        // No safety level may write the key.
        for mark in ["x-ck-level", "x-ck-safety", "x-ck-bound", "x-ck-ordering"] {
            assert!(node.get(mark).is_none(), "{mark}");
        }
    }
    assert_eq!(check["x-ck-apply"], "live");
    assert_eq!(check["x-ck-layers"], json!(["user"]));
    let context = ValidationContext::default();
    for mode in ["tap", "tap_and_check"] {
        let value = json!({"approvals":{"card_check":mode}});
        assert!(schema.validate_layer(Layer::User, &value, &context).is_ok());
        for layer in [Layer::Workspace, Layer::Project] {
            assert!(schema.validate_layer(layer, &value, &context).is_err());
        }
        let harness = json!({"harnesses":{"opencode":value}});
        assert!(schema
            .validate_layer(Layer::User, &harness, &context)
            .is_err());
    }
    // The file's other settings still apply, and the key adds nothing.
    let resolved = |file| {
        let effective = schema
            .review_tuple(&[LayerValue::new(Layer::User, file)], &context)
            .unwrap()
            .effective;
        let resolved =
            resolve_config_for_mode(&[user_fixture(effective)], None, ConfigMode::Subc(None));
        assert!(resolved.errors.is_empty(), "{:?}", resolved.errors);
        assert_eq!(
            resolved.config.sandbox.escape,
            crate::config::SandboxEscape::Allow
        );
        assert!(resolved.config.format_on_edit);
        json!(resolved.config)
    };
    let mut file = json!({"sandbox":{"escape":"allow"}, "format_on_edit":true});
    let without = resolved(file.clone());
    file["approvals"] = json!({"card_check":"tap_and_check"});
    assert_eq!(resolved(file), without);
    let invalid = json!({"approvals":{"card_check":"unknown"}});
    assert!(schema
        .validate_layer(Layer::User, &invalid, &context)
        .is_err());
}

#[test]
fn config_settings_harness_overrides_are_closed_and_inherit() {
    let schema = validated();
    fn has_default(node: &Value) -> bool {
        match node {
            Value::Object(map) => map.contains_key("default") || map.values().any(has_default),
            Value::Array(items) => items.iter().any(has_default),
            _ => false,
        }
    }
    let block = &schema.normalized()["properties"]["harnesses"]["patternProperties"][MAP_KEY];
    assert!(!has_default(block));
    let context = ValidationContext::default();
    let value =
        json!({"bash": {"rewrite": true}, "harnesses": {"opencode": {"bash": {"enabled": false}}}});
    let effective = schema
        .review_tuple(&[LayerValue::new(Layer::User, value)], &context)
        .unwrap()
        .effective;
    assert_eq!(
        effective["harnesses"]["opencode"]["bash"],
        json!({"enabled": false})
    );
    let bound = crate::config_resolve::resolve_config_for_harness(
        &[user_fixture(effective)],
        Some(&crate::harness::Harness::Opencode),
    );
    assert!(bound.errors.is_empty());
    assert!(!bound.config.bash.enabled);
    assert!(bound.config.experimental_bash_rewrite);
    for excluded in [
        "memory",
        "storage",
        "index",
        "indexes",
        "remote_exec",
        "subc",
        "backup",
    ] {
        let value = json!({"harnesses":{"opencode":{(excluded):{}}}});
        let issue = schema
            .validate_layer(Layer::User, &value, &context)
            .unwrap_err();
        assert_eq!(issue.path, format!("/harnesses/opencode/{excluded}"));
    }
    for (section, excluded) in [
        ("lsp", "servers"),
        ("sandbox", "profile"),
        ("semantic", "backend"),
    ] {
        let value = json!({"harnesses":{"opencode":{(section):{(excluded):{}}}}});
        let issue = schema
            .validate_layer(Layer::User, &value, &context)
            .unwrap_err();
        assert_eq!(
            issue.path,
            format!("/harnesses/opencode/{section}/{excluded}")
        );
    }
}

#[test]
fn config_settings_accepts_mac_user_shape_with_env_only_bash_override() {
    let schema = validated();
    let context = ValidationContext::default();
    // Only the paths and types come from the live file; these values are fabricated.
    let value = json!({
        "gh_shim": {"binary_path": "example/path"}, "git": {"co_author": "off"},
        "file_access": {"outside_project": "ask"},
        "semantic": {"backend": "fastembed", "model": "example-model", "timeout_ms": 1234},
        "harnesses": {"opencode": {"bash": {"env": {"EXAMPLE_VARIABLE": "example"}}}},
        "bash": {"subagent_background": true, "rewrite": false, "compress": false,
                 "background": false, "disclaim_privacy": false},
        "remote_exec": {"enabled": false, "default_demand": "example"},
        "subc": {"connection_file": "example/path"}, "lsp": {"idle_minutes": 42},
        "search": {"rerank": {"backend": "off", "model": "example-model", "top_n": 12}},
        "github": {"read": false, "write": false}, "disabled_tools": [],
        "indexes": {"trigram": false, "semantic": false}
    });
    schema
        .validate_layer(Layer::User, &value, &context)
        .unwrap();
    let effective = schema
        .review_tuple(&[LayerValue::new(Layer::User, value.clone())], &context)
        .unwrap()
        .effective;
    assert_eq!(
        effective.pointer("/harnesses/opencode/bash"),
        value.pointer("/harnesses/opencode/bash")
    );
}

#[test]
fn config_settings_shell_provider_stays_absent_in_a_blank_effective_view() {
    use crate::config_resolve::{resolve_config_for_mode, ConfigMode};
    let schema = validated();
    let provider = &schema.normalized()["properties"]["shell"]["properties"]["env_provider"];
    assert_eq!(provider["type"], "object");
    assert_eq!(provider["x-ck-required"], false);
    assert!(provider.get("default").is_none());
    assert!(provider["properties"]["timeout_ms"]["default"].is_number());

    let blank = json!({});
    let mut effective = schema
        .review_tuple(
            &[LayerValue::new(Layer::User, blank.clone())],
            &ValidationContext::default(),
        )
        .unwrap()
        .effective;
    assert!(effective.pointer("/shell/env_provider").is_none());
    effective["sandbox"]["profile"]
        .as_object_mut()
        .unwrap()
        .remove("head");
    let reviewed =
        resolve_config_for_mode(&[user_fixture(effective)], None, ConfigMode::Subc(None));
    let ungated = resolve_config_for_mode(&[user_fixture(blank)], None, ConfigMode::Subc(None));
    assert!(reviewed.errors.is_empty());
    assert!(ungated.errors.is_empty());
    assert!(reviewed.config.shell.env_provider.is_none());
    assert_eq!(json!(reviewed.config), json!(ungated.config));
}

#[test]
fn config_settings_shell_provider_keeps_its_existing_file_shapes() {
    let schema = validated();
    let context = ValidationContext::default();
    for provider in [
        json!({"kind":"mise"}),
        json!({"kind":"direnv"}),
        json!({"kind":"custom", "command":["example"], "watch":["tool.toml"], "timeout_ms":500}),
    ] {
        let value = json!({"shell": {"env_provider": provider}});
        let effective = schema
            .review_tuple(&[LayerValue::new(Layer::User, value.clone())], &context)
            .unwrap()
            .effective;
        let mut expected = value["shell"]["env_provider"].clone();
        expected
            .as_object_mut()
            .unwrap()
            .entry("timeout_ms")
            .or_insert(json!(2000));
        expected
            .as_object_mut()
            .unwrap()
            .entry("watch")
            .or_insert(json!([]));
        assert_eq!(effective["shell"]["env_provider"], expected);
    }
    for text in [
        include_str!(
            "../../../../aft/tests/fixtures/config_parity/shell_env_provider_user_opencode/user.jsonc"
        ),
        include_str!(
            "../../../../aft/tests/fixtures/config_parity/shell_env_provider_custom_opencode/user.jsonc"
        ),
        include_str!(
            "../../../../aft/tests/fixtures/config_parity/shell_env_provider_harness_watch_pi/user.jsonc"
        ),
    ] {
        let value: Value = serde_json::from_str(text).unwrap();
        let effective = schema
            .review_tuple(&[LayerValue::new(Layer::User, value.clone())], &context)
            .unwrap()
            .effective;
        let harness = Some(&crate::harness::Harness::Pi);
        let reviewed =
            crate::config_resolve::resolve_config_for_harness(&[user_fixture(effective)], harness);
        let ungated =
            crate::config_resolve::resolve_config_for_harness(&[user_fixture(value)], harness);
        assert_eq!(reviewed.errors, ungated.errors);
        assert_eq!(reviewed.config.shell, ungated.config.shell);
    }
}

#[test]
fn config_settings_gate_requires_whole_number_idle_windows() {
    let schema = validated();
    let context = ValidationContext::default();
    for key in ["root_ttl_minutes", "checkout_hours"] {
        let fraction = json!({"idle":{(key): 5.5}});
        let refused = schema
            .validate_layer(Layer::User, &fraction, &context)
            .unwrap_err();
        assert_eq!(refused.path, format!("/idle/{key}"));
        assert_eq!(refused.code, RefusalCode::ValueInvalid);
        let resolved = crate::config_resolve::resolve_config(&[user_fixture(fraction)]);
        assert!(resolved.errors.is_empty());
        assert!(resolved
            .warnings
            .iter()
            .any(|warning| warning.key == format!("idle.{key}")));
        schema
            .validate_layer(Layer::User, &json!({"idle":{(key): 6}}), &context)
            .unwrap();
    }
}

#[test]
fn config_settings_gate_closes_each_standing_index_root() {
    let schema = validated();
    let context = ValidationContext::default();
    let path = if cfg!(windows) {
        "C:/example"
    } else {
        "/example"
    };
    let value = json!({"index":{"roots":[{"path":path,"indexes":["search"]}]}});
    schema
        .validate_layer(Layer::User, &value, &context)
        .unwrap();
    let mut with_extra = value;
    with_extra["index"]["roots"][0]["unexpected"] = json!(true);
    let refused = schema
        .validate_layer(Layer::User, &with_extra, &context)
        .unwrap_err();
    assert_eq!(refused.path, "/index/roots/0/unexpected");
    assert_eq!(refused.code, RefusalCode::ValueInvalid);
    let resolved = crate::config_resolve::resolve_config(&[user_fixture(with_extra)]);
    assert!(resolved.errors.is_empty());
    assert_eq!(resolved.config.index.roots[0].path, path);
    assert!(resolved
        .warnings
        .iter()
        .any(|warning| warning.code == "unknown_index_root_field"));
}

#[test]
fn config_settings_has_three_top_level_setup_sections() {
    let schema = validated();
    let marks: serde_json::Map<_, _> = schema.normalized()["properties"]
        .as_object()
        .unwrap()
        .iter()
        .filter_map(|(name, field)| Some((name.clone(), field.get("x-ck-setup")?.clone())))
        .collect();
    assert_eq!(
        Value::Object(marks),
        json!({
            "github": {"feature":"github", "order":10, "recommended":{
                "/github/read":true
            }},
            "remote_exec": {"feature":"remote_exec", "order":20, "recommended":{
                "/remote_exec/enabled":true
            }},
            "semantic": {"feature":"semantic", "order":30, "recommended":{}}
        })
    );
}

#[test]
fn config_settings_declares_only_keywords_subconscious_enforces() {
    // Subconscious refuses these on ordinary settings because it does not
    // enforce them; inside a `x-ck-kind: "json"` value they still apply.
    const REFUSED: &[&str] = &[
        "minProperties",
        "maxProperties",
        "dependentRequired",
        "dependentSchemas",
        "prefixItems",
        "contains",
        "minContains",
        "maxContains",
        "unevaluatedItems",
        "multipleOf",
        "format",
        "contentEncoding",
        "contentMediaType",
        "contentSchema",
        "readOnly",
        "writeOnly",
        "$id",
        "$anchor",
        "$dynamicAnchor",
        "$vocabulary",
        "definitions",
        "dependencies",
        "$recursiveAnchor",
        "$recursiveRef",
        "additionalItems",
        "propertyNames",
        "not",
        "allOf",
        "anyOf",
        "if",
    ];
    fn walk(node: &Value, path: &str, found: &mut Vec<String>) {
        let Some(object) = node.as_object() else {
            return;
        };
        if object.get("x-ck-kind").and_then(Value::as_str) == Some("json") {
            return;
        }
        for (key, child) in object {
            let names_settings =
                path.ends_with("/properties") || path.ends_with("/patternProperties");
            if !names_settings && REFUSED.contains(&key.as_str()) {
                found.push(format!("{path}/{key}"));
            }
            match child {
                Value::Object(_) => walk(child, &format!("{path}/{key}"), found),
                Value::Array(items) => {
                    for (at, item) in items.iter().enumerate() {
                        walk(item, &format!("{path}/{key}/{at}"), found);
                    }
                }
                _ => {}
            }
        }
    }
    let mut found = Vec::new();
    walk(&settings_declaration(), "", &mut found);
    assert!(found.is_empty(), "keywords Subconscious refuses: {found:?}");
}

#[test]
fn config_settings_index_root_indexes_offer_exactly_resolved_kinds() {
    // The resolver accepts exactly these names (see `resolve_index_config`);
    // the schema only lists them so Settings shows a fixed choice.
    let allowed: Vec<Value> = crate::config::IndexKind::ALL
        .iter()
        .map(|kind| json!(kind.as_str()))
        .collect();
    for name in ["search", "semantic", "callgraph"] {
        assert!(
            crate::config::IndexKind::from_name(name).is_some(),
            "resolver must accept {name}"
        );
    }
    assert_eq!(
        allowed,
        vec![json!("search"), json!("semantic"), json!("callgraph")]
    );
    let editor_items = editor_schema()
        .pointer("/properties/index/properties/roots/items/properties/indexes/items")
        .expect("index.roots[].indexes items")
        .clone();
    assert_eq!(editor_items["type"], "string");
    assert_eq!(editor_items["enum"], Value::Array(allowed.clone()));
    let served_items = settings_declaration()
        .pointer("/properties/index/properties/roots/items/properties/indexes/items")
        .expect("served index.roots[].indexes items")
        .clone();
    assert_eq!(served_items["type"], "string");
    assert_eq!(served_items["enum"], Value::Array(allowed));
    // Plain enum only, without per-value titles.
    assert!(served_items.get("oneOf").is_none());
    assert!(served_items.get("anyOf").is_none());
    validated();
}

#[test]
fn config_settings_titled_string_choices_keep_titles_and_refuse_unknown() {
    // A titled string choice is a string node whose `oneOf` branches are
    // each exactly `{const, title}`. The normalized schema keeps the titles
    // for the Settings form, and values outside the declared constants are
    // still refused.
    let schema = validated();
    let context = ValidationContext::default();
    for (name, consts, titles) in [
        (
            "edit_mode",
            &["default", "hashline"][..],
            &["Find and replace", "Tagged lines"][..],
        ),
        (
            "configure_warnings_delivery",
            &["toast", "log", "chat"][..],
            &["Pop-up notice", "Log file only", "Message in the chat"][..],
        ),
    ] {
        let branches = schema.normalized()["properties"][name]["oneOf"]
            .as_array()
            .unwrap_or_else(|| panic!("{name} keeps a titled oneOf"));
        assert_eq!(
            branches
                .iter()
                .map(|branch| branch["const"].as_str().unwrap())
                .collect::<Vec<_>>(),
            consts,
            "{name} consts"
        );
        assert_eq!(
            branches
                .iter()
                .map(|branch| branch["title"].as_str().unwrap())
                .collect::<Vec<_>>(),
            titles,
            "{name} titles"
        );
        for value in consts {
            let mut layer = serde_json::Map::new();
            layer.insert(name.to_owned(), json!(value));
            schema
                .validate_layer(Layer::User, &Value::Object(layer), &context)
                .unwrap_or_else(|_| panic!("{name} accepts {value}"));
        }
        let mut layer = serde_json::Map::new();
        layer.insert(name.to_owned(), json!("not a choice"));
        let refused = schema
            .validate_layer(Layer::User, &Value::Object(layer), &context)
            .unwrap_err();
        assert_eq!(refused.path, format!("/{name}"));
        assert_eq!(refused.code, RefusalCode::ValueInvalid);
    }
}

#[test]
fn config_settings_page_descriptions_and_choice_names() {
    let schema = validated();
    let editor = editor_schema();
    let served = schema.normalized();
    for (path, text) in page::DESCRIPTIONS {
        let node = served
            .pointer(&format!("/properties{}", page::pointer(path)))
            .unwrap_or_else(|| panic!("{path}"));
        let description = node["description"].as_str().unwrap();
        let expected = if layers::next_session(path) {
            format!("{text} {}", layers::NEXT_SESSION)
        } else {
            (*text).to_owned()
        };
        assert_eq!(description, expected, "{path}");
    }
    let context = ValidationContext::default();
    for (path, choices) in [
        (
            "validate_on_edit",
            &[("syntax", "Syntax only"), ("full", "Syntax and types")][..],
        ),
        (
            "file_access.outside_project",
            &[
                ("allow", "Allow"),
                ("ask_to_change", "Ask before a change"),
                ("ask", "Ask before reading too"),
                ("refuse", "Refuse"),
            ][..],
        ),
        (
            "sandbox.profile.worker",
            &[
                ("off", "Off"),
                ("credentials", "Credentials only"),
                ("standard", "Standard"),
                ("strict", "Strict"),
            ][..],
        ),
        (
            "sandbox.profile.head",
            &[
                ("off", "Off"),
                ("credentials", "Credentials only"),
                ("standard", "Standard"),
                ("strict", "Strict"),
            ][..],
        ),
        (
            "sandbox.escape",
            &[("allow", "Allow"), ("ask", "Ask me")][..],
        ),
        (
            "approvals.card_check",
            &[
                ("tap", "Tap to approve"),
                ("tap_and_check", "Verify it's you to approve"),
            ][..],
        ),
        (
            "bash.changed_files",
            &[
                ("off", "Off"),
                ("list", "List of files"),
                ("diff", "Changes"),
            ][..],
        ),
        (
            "bash.project_filters",
            &[
                ("always", "Always"),
                ("trusted_only", "Trusted projects only"),
            ][..],
        ),
        (
            "bash.priority",
            &[("low", "Give way to your apps"), ("normal", "Normal")][..],
        ),
        (
            "shell.env_provider.kind",
            &[
                ("mise", "mise"),
                ("direnv", "direnv"),
                ("custom", "Your own command"),
            ][..],
        ),
        (
            "lsp.python",
            &[("pyright", "Pyright"), ("ty", "ty"), ("auto", "Automatic")][..],
        ),
        ("memory", &[("lean", "Lean"), ("balanced", "Balanced")][..]),
    ] {
        let pointer = format!("/properties{}", page::pointer(path));
        let node = served.pointer(&pointer).unwrap();
        let expected: Vec<Value> = choices
            .iter()
            .map(|(value, title)| json!({"const": value, "title": title}))
            .collect();
        assert_eq!(node["oneOf"], Value::Array(expected), "{path}");
        assert!(node.get("enum").is_none(), "{path}");
        // Naming the choices keeps the accepted values and the default.
        let editor_node = editor.pointer(&pointer).unwrap();
        let values: Vec<_> = choices.iter().map(|(value, _)| json!(value)).collect();
        assert_eq!(editor_node["enum"], Value::Array(values), "{path}");
        if let Some(default) = editor_node.get("default") {
            assert_eq!(node.get("default"), Some(default), "{path}");
        }
        let layer = |value: Value| {
            path.rsplit('.')
                .fold(value, |inner, key| json!({ (key): inner }))
        };
        for (value, _) in choices {
            schema
                .validate_layer(Layer::User, &layer(json!(value)), &context)
                .unwrap_or_else(|error| panic!("{path} accepts {value}: {error:?}"));
        }
        let refused = schema
            .validate_layer(Layer::User, &layer(json!("not a choice")), &context)
            .unwrap_err();
        assert_eq!(
            refused.path,
            format!("/{}", path.replace('.', "/")),
            "{path}"
        );
        assert_eq!(refused.code, RefusalCode::ValueInvalid, "{path}");
    }
}

#[test]
fn config_settings_page_order_and_sections() {
    let schema = validated();
    let declaration = settings_declaration();
    for served in [&declaration, schema.normalized()] {
        let fields = served["properties"].as_object().unwrap();
        let mut placed = Vec::new();
        for (name, field) in fields {
            if field["x-ck-hidden"] == true {
                assert!(field.get("x-ck-order").is_none(), "{name}");
                assert!(field.get("x-ck-section").is_none(), "{name}");
                continue;
            }
            let order = field["x-ck-order"]
                .as_u64()
                .unwrap_or_else(|| panic!("visible {name} has no place on the page"));
            placed.push((order, name.as_str(), field["x-ck-section"].as_str()));
        }
        placed.sort();
        assert_eq!(
            placed,
            [
                (10, "file_access", None),
                (20, "sandbox", None),
                (21, "secrets", None),
                (30, "bash", None),
                (40, "edit_mode", Some("Edits")),
                (41, "format_on_edit", Some("Edits")),
                (42, "formatter", Some("Edits")),
                (43, "formatter_timeout_secs", Some("Edits")),
                (44, "validate_on_edit", Some("Edits")),
                (45, "checker", Some("Edits")),
                (46, "type_checker_timeout_secs", Some("Edits")),
                (50, "backup", None),
                (60, "github", None),
                (61, "git", None),
                (70, "indexes", None),
                (71, "search", None),
                (72, "semantic", None),
                (80, "inspect", None),
                (81, "lsp", None),
                (90, "revision_reads", Some("Tools")),
                (91, "url_fetch_allow_private", Some("Tools")),
                (92, "documents", Some("Tools")),
                (100, "remote_exec", None),
                (101, "shell", None),
                (102, "index", None),
                (103, "gh_shim", None),
                (110, "storage", None),
                (111, "durability", None),
                (112, "idle", None),
                (113, "experimental", None),
                (120, "memory", None),
            ]
        );
    }
    // Only top-level settings are placed; nothing below them, including the
    // per-app overrides under the `harnesses` setting, carries either mark.
    fn marks(node: &Value, path: &str, found: &mut Vec<String>) {
        match node {
            Value::Object(map) => {
                for (key, child) in map {
                    if matches!(key.as_str(), "x-ck-order" | "x-ck-section") {
                        found.push(path.to_owned());
                    }
                    marks(child, &format!("{path}/{key}"), found);
                }
            }
            Value::Array(items) => items.iter().for_each(|item| marks(item, path, found)),
            _ => {}
        }
    }
    for (name, field) in declaration["properties"].as_object().unwrap() {
        let mut found = Vec::new();
        for (key, child) in field.as_object().unwrap() {
            marks(child, &format!("/{name}/{key}"), &mut found);
        }
        assert!(found.is_empty(), "{found:?}");
    }
}

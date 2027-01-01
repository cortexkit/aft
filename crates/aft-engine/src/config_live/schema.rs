//! Subconscious's managed settings schema, projected from the editor schema.

use crate::{config_live::restart_required, config_resolve::schema::editor_schema};
use serde_json::{json, Value};

mod defaults;
mod guards;
mod harness;
mod layers;
mod levels;
mod page;
mod safety;
mod titles;

#[doc(hidden)]
pub fn settings_restart_required(path: &str) -> bool {
    // Standing maintenance reads the new user list immediately when no session
    // is bound. Bound sessions still defer the list to their next configure.
    path != "index.roots" && layers::user_only(path) && restart_required(path)
}

const MAP_KEY: &str = "^.+$";

// These settings act only inside a plugin process, so the daemon never reads their values.
const PLUGIN_ONLY_KEYS: &[&str] = &[
    "$schema",
    "auto_update",
    "bridge",
    "pi",
    "bash.powershell_tool",
    "configure_warnings_delivery",
    "bash.host_fallback",
    "bash.subagent_background",
    "bash.match_unreadable_text",
    "subc.client_reaper",
];

// The managed Settings page hides these settings: plugins use `subc` to connect,
// and managed sessions neither use per-app overrides nor honor the toggle for
// yielding on a person's message. The persona picks a managed session's tools;
// main agents don't get `bash_watch`, and workers wait up to `worker_wait_max_ms`.
const STACK_HIDDEN_SETTINGS: &[&str] = &[
    "subc",
    "harnesses",
    "disabled_tools",
    "bash.detach_on_user_message",
    "bash.watch_sync_max_ms",
];

// Approvals decides which cards need a check. AFT ignores this value, but it
// declares the key: earlier versions wrote it to people's settings files, and
// the daemon refuses the whole file over one key that the schema doesn't have.
const SETTINGS_OF_APPROVALS: &[&str] = &["approvals", "approvals.card_check"];

/// Hide settings from the page without removing daemon validation.
fn hide_page_settings(fields: &mut Value) {
    for path in PLUGIN_ONLY_KEYS
        .iter()
        .chain(STACK_HIDDEN_SETTINGS)
        .chain(SETTINGS_OF_APPROVALS)
    {
        let pointer = format!("/{}", path.replace('.', "/properties/"));
        if let Some(node) = fields.pointer_mut(&pointer) {
            node["x-ck-hidden"] = json!(true);
        }
    }
}

/// Generate the declaration without registering it or reading a settings file.
pub fn settings_declaration() -> Value {
    let mut schema = editor_schema();
    let fields = schema["properties"].as_object_mut().expect("raw settings");
    // Older user files can still reach the daemon before a plugin rewrites them.
    fields.insert(
        "restrict_to_project_root".into(),
        json!({"type": "boolean"}),
    );
    // Keep entries as individually named rows. The filter compiler, not the
    // service, checks regexes and the count and size of definitions.
    fields["bash"]["properties"]["filters"]["additionalProperties"] = filter_definition();
    let overrides = harness::fields(fields);
    // The daemon does not allow hidden marks inside dynamic maps like harnesses.
    fields["restrict_to_project_root"]["x-ck-hidden"] = json!(true);
    let harnesses = fields.get_mut("harnesses").expect("harness map");
    harnesses["additionalProperties"] = json!({"type": "object", "properties": overrides});
    for key in ["root_ttl_minutes", "checkout_hours"] {
        let idle = schema["properties"]["idle"]["properties"][key]
            .as_object_mut()
            .expect("idle setting schema");
        idle.remove("not");
        idle.insert("type".into(), json!("integer"));
    }
    annotate_cache_dir(&mut schema["properties"]["storage"]["properties"]["cache_dir"]);
    // Settings can show one rule per map. The editor's rules for the number of
    // programs and for sudo are checked in AFT's review of a change instead.
    let programs = schema["properties"]["sandbox"]["properties"]["programs"]
        .as_object_mut()
        .expect("program rules");
    programs.remove("propertyNames");
    programs.remove("patternProperties");
    programs.remove("maxProperties");
    schema["properties"]["dev"] = json!({
        "type": "object",
        "description": "Development settings for AFT benchmarks.",
        "x-ck-hidden": true,
        "properties": {
            "text_overrides": {
                "type": "object",
                "description": "Map benchmark catalog text override names to absolute file paths.",
                "additionalProperties": {"type": "string"},
                "x-ck-hidden": true,
                "x-ck-kind": "json"
            }
        }
    });
    declare(&mut schema, "", Some(&defaults::values()), "", false);
    describe_for_page(&mut schema["properties"]);
    annotate_string_choices(&mut schema);
    annotate_nested_choices(&mut schema["properties"]);
    // Levels skip hidden settings, so hide them first.
    hide_page_settings(&mut schema["properties"]);
    levels::annotate(&mut schema);
    // The editor schema's public URL means nothing to Subconscious, which
    // refuses `$id` in a declaration.
    schema
        .as_object_mut()
        .expect("settings schema")
        .remove("$id");
    setup_sections(&mut schema["properties"]);
    order_page(&mut schema["properties"]);
    schema
}

fn filter_definition() -> Value {
    let strings = json!({"type":"array","items":{"type":"string"}});
    let count = json!({"type":"integer","minimum":0});
    let section = |properties| json!({"type":"object","properties":properties});
    section(json!({
        "filter": section(json!({"matches": strings, "description": {"type":"string"}})),
        "strip": section(json!({"patterns": strings})),
        "truncate": section(json!({"line_max": count})),
        "cap": section(json!({"max_lines": count, "keep": {"type":"string"}})),
        "class_cap": section(json!({"class": {"type":"string"}, "max": count, "patterns": strings})),
        "shortcircuit": section(json!({"when": {"type":"string"}, "replacement": {"type":"string"}})),
        "ansi": section(json!({"strip": {"type":"boolean"}}))
    }))
}

/// Replace the editor text of the settings the page describes in its own words.
/// This runs after `declare`, so children that have no description of their
/// own keep the text they took from their group.
fn describe_for_page(fields: &mut Value) {
    for (path, text) in page::DESCRIPTIONS {
        let mut description = (*text).to_owned();
        if layers::next_session(path) {
            description.push(' ');
            description.push_str(layers::NEXT_SESSION);
        }
        fields
            .pointer_mut(&page::pointer(path))
            .unwrap_or_else(|| panic!("described setting {path}"))["description"] =
            json!(description);
    }
}

fn annotate_cache_dir(cache_dir: &mut Value) {
    // The settings editor edits a tagged choice as one JSON value.
    cache_dir["x-ck-kind"] = json!("json");
    for branch in cache_dir["oneOf"]
        .as_array_mut()
        .expect("cache directory choices")
    {
        let kind = branch["properties"]["kind"]["const"]
            .as_str()
            .unwrap()
            .to_owned();
        let (description, kind_description) = match Some(kind.as_str()) {
            Some("default") => (
                "AFT's default place for disk caches.",
                "Select the default cache behavior.",
            ),
            Some("main_disk") => (
                "Keep disk caches inside AFT's storage folder.",
                "Select the storage root for disk caches.",
            ),
            Some("dir") => (
                "Keep disk caches in a folder you choose, for example on another drive.",
                "Select an explicit cache parent directory.",
            ),
            other => panic!("unknown cache directory choice: {other:?}"),
        };
        branch["title"] = json!(titles::title(&format!("storage.cache_dir: {kind}"))
            .expect("cache directory choice title"));
        branch["description"] = json!(description);
        branch["properties"]["kind"]["description"] = json!(kind_description);
        if let Some(path) = branch["properties"].get_mut("path") {
            path["title"] = json!(titles::title("storage.cache_dir: dir.path").unwrap());
            path["description"] =
                json!("Absolute path of an existing folder. ~ means your home folder.");
        }
    }
}

fn annotate_string_choices(schema: &mut Value) {
    // Titled string choices use the fleet shape: a string node whose `oneOf`
    // branches are each exactly `{const, title}`. The accepted values,
    // defaults and descriptions stay unchanged; the branches only name them.
    for (name, consts) in [
        ("edit_mode", &["default", "hashline"][..]),
        ("configure_warnings_delivery", &["toast", "log", "chat"][..]),
        ("validate_on_edit", &["syntax", "full"][..]),
        ("memory", &["lean", "balanced"][..]),
    ] {
        let title_key = |value: &str| format!("{name}: {value}");
        let branches = Value::Array(
            consts
                .iter()
                .map(|value| {
                    json!({
                        "const": value,
                        "title": titles::title(&title_key(value))
                            .expect("string choice title"),
                    })
                })
                .collect(),
        );
        let top = schema["properties"][name]
            .as_object_mut()
            .expect("string choice setting");
        top.insert("oneOf".into(), branches.clone());
        top.remove("enum");
        // Indexing would insert a null for a setting the harness map leaves out.
        let harness = schema
            .pointer_mut(&format!(
                "/properties/harnesses/patternProperties/{MAP_KEY}/properties/{name}"
            ))
            .and_then(Value::as_object_mut);
        if let Some(harness) = harness {
            harness.insert("oneOf".into(), branches);
            harness.remove("enum");
        }
    }
}

fn annotate_nested_choices(fields: &mut Value) {
    // Names the string choices of settings inside groups with the same shape,
    // keeping the values in the order the editor schema lists them.
    for path in [
        "semantic.backend",
        "semantic.documents",
        "search.rerank.backend",
        "sandbox.worker_escape_route",
        "file_access.outside_project",
        "sandbox.profile.worker",
        "sandbox.profile.head",
        "sandbox.escape",
        "approvals.card_check",
        "bash.changed_files",
        "bash.project_filters",
        "bash.priority",
        "shell.env_provider.kind",
        "lsp.python",
    ] {
        let node = fields
            .pointer_mut(&page::pointer(path))
            .and_then(Value::as_object_mut)
            .expect("string choice setting");
        let Some(Value::Array(values)) = node.remove("enum") else {
            panic!("expected string choices for {path}");
        };
        let branches = values.into_iter().map(|value| {
            let value = value.as_str().expect("string choice");
            let title = titles::title(&format!("{path}: {value}")).expect("string choice title");
            let mut branch = json!({"const": value, "title": title});
            if value == "synapse" {
                branch["x-ck-requires"] = json!(["local-embed-rerank/v1"]);
            }
            branch
        });
        node.insert("oneOf".into(), Value::Array(branches.collect()));
    }
}

fn setup_sections(fields: &mut Value) {
    for (feature, order, recommended) in [
        ("github", 10, json!({"/github/read": true})),
        ("remote_exec", 20, json!({"/remote_exec/enabled": true})),
        // Offer backend selection without recommending a backend. Disabling
        // meaning search is a separate setting under `indexes`.
        ("semantic", 30, json!({})),
    ] {
        fields[feature]["x-ck-setup"] =
            json!({"feature": feature, "order": order, "recommended": recommended});
    }
}

/// Place each visible top-level setting on the page, and name the two sections
/// that gather loose settings. The page orders a section by its members' lowest
/// number.
fn order_page(fields: &mut Value) {
    for (step, (members, section)) in page::ORDER.iter().enumerate() {
        for (offset, name) in members.iter().enumerate() {
            let node = fields
                .get_mut(*name)
                .unwrap_or_else(|| panic!("ordered setting {name}"));
            node["x-ck-order"] = json!((step + 1) * 10 + offset);
            if let Some(section) = section {
                node["x-ck-section"] = json!(section);
            }
        }
    }
}

fn annotate_dependencies(node: &mut serde_json::Map<String, Value>, path: &str) {
    match path {
        "remote_exec" => {
            node.insert("x-ck-requires".into(), json!(["exec-remote/v1"]));
        }
        "remote_exec.default_demand" => {
            node.insert(
                "x-ck-shown-when".into(),
                json!({"setting": "/remote_exec/enabled", "equals": true}),
            );
        }
        _ => {}
    }
    let platforms: &[&str] = match path {
        "bash.disclaim_privacy" | "durability.macos_full_sync" => &["macos"],
        "bash.linux_scope" | "bash.linux_scope_max_runtime_secs" => &["linux"],
        _ => return,
    };
    node.insert("x-ck-platforms".into(), json!(platforms));
}

fn declare(
    schema: &mut Value,
    path: &str,
    default: Option<&Value>,
    parent_description: &str,
    harness: bool,
) {
    let node = schema.as_object_mut().expect("settings schema node");
    if let Some(title) = titles::title(path) {
        node.insert("title".into(), json!(title));
    }
    // The settings validator rejects dependency marks inside dynamic maps such as harnesses.
    if !harness {
        annotate_dependencies(node, path);
    }
    let positional_default = node.remove("default");
    let default = if harness {
        None
    } else if path.starts_with("shell.env_provider.") {
        // These member defaults apply only when a provider is selected.
        default.or(positional_default.as_ref())
    } else {
        default
    };
    let mut description = node
        .get("description")
        .and_then(Value::as_str)
        .unwrap_or_else(|| leaf_description(path, parent_description))
        .to_owned();
    if layers::next_session(path) {
        description.push(' ');
        description.push_str(layers::NEXT_SESSION);
        node.insert("description".into(), json!(description));
        if let Some(text) = node.get_mut("markdownDescription") {
            if let Some(markdown) = text.as_str() {
                *text = json!(format!("{markdown} {}", layers::NEXT_SESSION));
            }
        }
    }
    layers::set(node, path);
    if !harness {
        safety::set(node, path);
        guards::set(node, path);
    }
    node.insert(
        "x-ck-apply".into(),
        json!(if settings_restart_required(path) {
            "module_restart"
        } else if layers::new_sessions(path) {
            "new_sessions"
        } else {
            "live"
        }),
    );
    if let Some(default) = default.filter(|v| !v.is_null()) {
        // Defaults for fixed objects come from their leaves; maps, arrays and
        // tagged choices take their default as a whole value.
        if !node.contains_key("properties") {
            node.insert("default".into(), default.clone());
        }
    } else if !path.is_empty() {
        node.insert("x-ck-required".into(), json!(false));
    }
    if node.get("x-ck-kind").and_then(Value::as_str) == Some("json") {
        // The JSON validator checks these children as assertions on one value,
        // not as settings. Keep additionalProperties to reject unknown fields.
        return;
    }
    // Subconscious refuses keywords it does not enforce on ordinary settings.
    // The schema generator adds `format` to integers ("uint64" and so on);
    // every unsigned one also carries `minimum: 0`, so nothing is lost.
    node.remove("format");
    let structural = node.get("type") == Some(&json!("object"));
    if structural {
        node.insert("unevaluatedProperties".into(), json!(false));
        let additional = node.remove("additionalProperties");
        // One pattern holds the whole rule for names, because Settings offers a row
        // only for a map with a single pattern and checks a new name against it.
        let key = match path {
            "sandbox.programs" => crate::config_resolve::SANDBOX_PROGRAM_NAME,
            _ => MAP_KEY,
        };
        // The resolver only warns about unknown index entry fields when it
        // reads a file directly. Subconscious accepts only path and indexes.
        if let Some(values) = additional.filter(|v| v.is_object() && path != "index.roots.*") {
            node.insert("patternProperties".into(), json!({key: values}));
        }
    } else {
        node.entry("description").or_insert(json!(description));
    }
    if let Some(children) = node.get_mut("properties").and_then(Value::as_object_mut) {
        for (key, child) in children {
            let child_path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            declare(
                child,
                &child_path,
                default.and_then(|v| v.get(key)),
                &description,
                harness,
            );
        }
    }
    if let Some(child) = node.get_mut("items") {
        declare(child, &format!("{path}.*"), None, &description, harness);
    }
    if let Some(patterns) = node
        .get_mut("patternProperties")
        .and_then(Value::as_object_mut)
    {
        let (child_path, is_harness) = if path == "harnesses" {
            (String::new(), true)
        } else {
            (format!("{path}.*"), harness)
        };
        for child in patterns.values_mut() {
            declare(child, &child_path, None, &description, is_harness);
        }
    }
    // The branches of a string only name its values; they aren't settings.
    if node.get("type") == Some(&json!("string")) {
        return;
    }
    if let Some(branches) = node.get_mut("oneOf").and_then(Value::as_array_mut) {
        for branch in branches {
            declare(branch, path, None, &description, harness);
        }
    }
}

fn leaf_description<'a>(path: &str, parent: &'a str) -> &'a str {
    match path {
        "$schema" => "Link to the schema that lets editors check and complete this file.",
        "shell.env_provider.kind" => "`mise` (runs `mise env --json`), `direnv` (runs `direnv export json`; not supported on Windows) or `custom`.",
        "shell.env_provider.timeout_ms" => "Stop the environment loader after this many milliseconds.",
        "sandbox.profile.worker" => "Stamped Alfonso workers use `worker`; heads, unstamped routes, standalone invocations and default sessions use `head`.",
        "sandbox.profile.head" => "Stamped Alfonso workers use `worker`; heads, unstamped routes, standalone invocations and default sessions use `head`.",
        _ => parent,
    }
}

#[cfg(test)]
mod tests;

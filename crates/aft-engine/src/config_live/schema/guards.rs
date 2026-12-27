//! The settings that never ask "Verify it's you".
//!
//! `x-ck-guards: false` promises that no value of a setting lets anything do
//! more, reach more, spend more or send data somewhere else. Leave a setting out
//! when in doubt: it then goes on asking. In particular, these stay out:
//! - anything that can start a program, such as a formatter or a language server;
//! - what keeps earlier versions of files, because less of it loses work;
//! - limits on how much is sent to a paid or remote provider.

use serde_json::{json, Map, Value};

const NEVER_ASK: &[&str] = &[
    "memory",
    "edit_mode",
    "configure_warnings_delivery",
    "formatter_timeout_secs",
    "type_checker_timeout_secs",
    "inspect.tier2_pass_timeout_ms",
    "idle.root_ttl_minutes",
    "idle.checkout_hours",
    "pi.tool_presentation",
    "bash.changed_files",
    "bash.compress",
    "bash.priority",
    "bash.detach_on_user_message",
    "bash.long_running_reminder_enabled",
    "bash.long_running_reminder_interval_ms",
    "bash.foreground_wait_window_ms",
    "bash.watch_sync_max_ms",
    "bash.worker_wait_max_ms",
    "shell.env_provider.timeout_ms",
    "semantic.timeout_ms",
    "semantic.query_timeout_ms",
    "search.rerank.timeout_ms",
    "bridge.request_timeout_ms",
];

pub(super) fn set(node: &mut Map<String, Value>, path: &str) {
    if NEVER_ASK.contains(&path) {
        node.insert("x-ck-guards".into(), json!(false));
    }
}

#[cfg(test)]
#[test]
fn settings_that_never_ask_are_declared_and_accepted() {
    fn collect(node: &Value, path: &str, found: &mut Vec<String>) {
        if node.get("x-ck-guards").is_some() {
            assert_eq!(node["x-ck-guards"], json!(false), "{path}");
            found.push(path.to_owned());
        }
        for (key, child) in node["properties"].as_object().into_iter().flatten() {
            let path = if path.is_empty() {
                key.clone()
            } else {
                format!("{path}.{key}")
            };
            collect(child, &path, found);
        }
    }
    let declaration = super::settings_declaration();
    let accepted =
        subc_config::Schema::new(declaration.clone()).expect("the service accepts every mark");
    let mut expected = NEVER_ASK
        .iter()
        .map(|path| (*path).to_owned())
        .collect::<Vec<_>>();
    expected.sort();
    for schema in [&declaration, accepted.normalized()] {
        let mut found = Vec::new();
        collect(schema, "", &mut found);
        found.sort();
        assert_eq!(found, expected);
    }
}

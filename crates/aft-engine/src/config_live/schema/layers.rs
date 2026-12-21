use serde_json::{json, Map, Value};

pub(super) const NEXT_SESSION: &str = "Applies to sessions that start after the change.";

pub(crate) fn user_only(path: &str) -> bool {
    const SECTIONS: &[&str] = &[
        "subc",
        "bridge",
        "github",
        "gh_shim",
        "auto_update",
        "approvals",
        "index.roots",
        "shell.env_provider",
        "lsp.servers",
        "lsp.versions",
        "lsp.disabled",
        "bash.project_filters",
        "bash.runon_env",
        "storage",
        "durability",
        "memory",
        "sandbox.escape",
        "sandbox.read_deny",
        "sandbox.write_allow",
        "disabled_tools",
        "dev",
    ];
    SECTIONS.iter().any(|section| {
        path == *section
            || path
                .strip_prefix(section)
                .is_some_and(|suffix| suffix.starts_with('.'))
    }) || matches!(
        path,
        "semantic.backend"
            | "semantic.base_url"
            | "semantic.api_key"
            | "semantic.query_timeout_ms"
            | "search.rerank.model"
            | "search.rerank.endpoint"
            | "search.rerank.api_key"
            | "search.rerank.top_n"
            | "search.rerank.timeout_ms"
            | "lsp.auto_install"
            | "lsp.grace_days"
            | "bash.linux_scope"
            | "bash.linux_scope_max_runtime_secs"
            | "remote_exec.default_demand"
            | "formatter_timeout_secs"
            | "type_checker_timeout_secs"
            | "backup.enabled"
            | "backup.max_depth"
            | "file_access.outside_project"
            | "restrict_to_project_root"
            | "url_fetch_allow_private"
    )
}

pub(super) fn set(node: &mut Map<String, Value>, path: &str, harness: bool) {
    node.insert(
        "x-ck-layers".into(),
        if user_only(path) {
            json!(["user"])
        } else {
            json!(["user", "workspace", "project"])
        },
    );
    let (bound, ordering) = match path {
        "sandbox.profile.worker" | "sandbox.profile.head" => (
            "raise_only",
            Some(json!(["off", "credentials", "standard", "strict"])),
        ),
        "remote_exec.enabled" | "indexes.trigram" | "indexes.semantic" | "indexes.callgraph" => {
            ("lower_only", Some(json!([false, true])))
        }
        "lsp.max_servers"
        | "lsp.worker_rust_analyzers"
        | "lsp.idle_minutes"
        | "bash.memory_limit_mib" => ("lower_only", None),
        "lsp.idle_shutdown"
        | "bash.disclaim_privacy"
        | "pi.external_access_ask"
        | "sandbox.close_cortexkit_data" => ("raise_only", Some(json!([false, true]))),
        "inspect.diagnostics_timeout_ms" => ("raise_only", None),
        // `person` is the stricter choice: a project may move to it, never away.
        "sandbox.worker_escape_route" => ("raise_only", Some(json!(["head", "person"]))),
        // Keep the orderings on the user settings, but not on their harness overrides.
        "sandbox.escape" if !harness => ("raise_only", Some(json!(["allow", "ask"]))),
        "file_access.outside_project" if !harness => {
            ("raise_only", Some(json!(["allow", "ask", "refuse"])))
        }
        "approvals.card_check" if !harness => ("raise_only", Some(json!(["tap", "tap_and_check"]))),
        "github.shim" if !harness => ("raise_only", Some(json!([false, true]))),
        "bash.project_filters" if !harness => {
            ("raise_only", Some(json!(["always", "trusted_only"])))
        }
        path if path.starts_with("inspect.categories.") => {
            ("lower_only", Some(json!([false, true])))
        }
        _ => return,
    };
    node.insert("x-ck-bound".into(), json!(bound));
    if let Some(ordering) = ordering {
        node.insert("x-ck-ordering".into(), ordering);
    }
}

pub(super) fn next_session(path: &str) -> bool {
    matches!(
        path,
        "edit_mode"
            | "bash.background"
            | "bash.detach_on_user_message"
            | "bash.powershell_tool"
            | "semantic.model"
            | "semantic.timeout_ms"
            | "semantic.max_batch_size"
            | "semantic.max_input_tokens"
            | "semantic.max_files"
    )
}

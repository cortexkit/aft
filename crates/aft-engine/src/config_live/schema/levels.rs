use serde_json::{json, Value};

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    Simple,
    Advanced,
    Expert,
}

impl Level {
    fn as_str(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Advanced => "advanced",
            Self::Expert => "expert",
        }
    }
}

pub(super) fn annotate(schema: &mut Value) {
    annotate_children(schema, "");
}

fn annotate_children(node: &mut Value, path: &str) -> Option<Level> {
    if node["type"] != "object" || node.get("oneOf").is_some() || node["x-ck-kind"] == "json" {
        return None;
    }
    // Only named settings carry a level. Array elements and map entries inherit it.
    node.get_mut("properties")?
        .as_object_mut()?
        .iter_mut()
        .filter_map(|(name, child)| {
            let path = if path.is_empty() {
                name.clone()
            } else {
                format!("{path}.{name}")
            };
            // Hidden settings never show, so they and their children carry no level.
            if child["x-ck-hidden"] == true {
                return None;
            }
            let approved = approved_level(&path);
            // The format refuses a child shown at a more basic level than its
            // group, so a group takes the most basic level among its children.
            let level = annotate_children(child, &path).map_or(approved, |l| l.min(approved));
            child["x-ck-level"] = json!(level.as_str());
            Some(level)
        })
        .min()
}

fn approved_level(path: &str) -> Level {
    match path {
        "backup.enabled"
        | "bash.compress"
        | "documents"
        | "documents.scans"
        | "file_access"
        | "file_access.outside_project"
        | "format_on_edit"
        | "git.co_author"
        | "github.read"
        | "indexes.semantic"
        | "sandbox.profile" => Level::Simple,
        "approvals"
        | "approvals.card_check"
        | "backup"
        | "backup.max_depth"
        | "backup.max_file_size"
        | "bash"
        | "bash.background"
        | "bash.changed_files"
        | "bash.db_schema_hints"
        | "bash.enabled"
        | "bash.env"
        | "bash.filters"
        | "bash.long_running_reminder_enabled"
        | "bash.memory_limit_mib"
        | "bash.priority"
        | "bash.project_filters"
        | "bash.rewrite"
        | "bash.runon_env"
        | "checker"
        | "edit_mode"
        | "experimental.lsp_ty"
        | "formatter"
        | "formatter_timeout_secs"
        | "gh_shim"
        | "git"
        | "github"
        | "github.shim"
        | "github.write"
        | "index"
        | "index.roots"
        | "indexes"
        | "indexes.callgraph"
        | "indexes.trigram"
        | "inspect"
        | "inspect.categories"
        | "inspect.categories.complexity"
        | "inspect.categories.cycles"
        | "inspect.categories.dead_code"
        | "inspect.categories.diagnostics"
        | "inspect.categories.duplicates"
        | "inspect.categories.todos"
        | "inspect.categories.unused_exports"
        | "inspect.enabled"
        | "lsp"
        | "lsp.auto_install"
        | "lsp.diagnostics_on_edit"
        | "lsp.disabled"
        | "lsp.idle_minutes"
        | "lsp.idle_shutdown"
        | "lsp.max_servers"
        | "lsp.python"
        | "remote_exec"
        | "remote_exec.enabled"
        | "sandbox"
        | "sandbox.close_cortexkit_data"
        | "sandbox.escape"
        | "sandbox.profile.head"
        | "sandbox.profile.worker"
        | "sandbox.programs"
        | "sandbox.read_deny"
        | "sandbox.write_allow"
        | "sandbox.write_deny"
        | "sandbox.worker_escape_route"
        | "search"
        | "search.rerank"
        | "search.rerank.api_key"
        | "search.rerank.backend"
        | "search.rerank.endpoint"
        | "search.rerank.model"
        | "search.rerank.timeout_ms"
        | "search.rerank.top_n"
        | "semantic"
        | "semantic.api_key"
        | "semantic.backend"
        | "semantic.documents"
        | "semantic.base_url"
        | "semantic.max_files"
        | "semantic.model"
        | "shell"
        | "shell.env_provider.command"
        | "shell.env_provider.kind"
        | "shell.env_provider.timeout_ms"
        | "shell.env_provider.watch"
        | "storage"
        | "type_checker_timeout_secs"
        | "validate_on_edit" => Level::Advanced,
        "bash.disclaim_privacy"
        | "bash.foreground_wait_window_ms"
        | "bash.linux_scope"
        | "bash.linux_scope_max_runtime_secs"
        | "bash.long_running_reminder_interval_ms"
        | "bash.watch_sync_max_ms"
        | "bash.worker_wait_max_ms"
        | "durability"
        | "durability.macos_full_sync"
        | "experimental"
        | "gh_shim.binary_path"
        | "idle"
        | "idle.checkout_hours"
        | "idle.root_ttl_minutes"
        | "inspect.diagnostics_timeout_ms"
        | "inspect.duplicates"
        | "inspect.duplicates.expected_mirrors"
        | "inspect.tier2_pass_timeout_ms"
        | "lsp.grace_days"
        | "lsp.servers"
        | "lsp.versions"
        | "lsp.worker_rust_analyzers"
        | "memory"
        | "remote_exec.default_demand"
        | "revision_reads"
        | "secrets"
        | "secrets.local"
        | "secrets.local.enabled"
        | "semantic.max_batch_size"
        | "semantic.max_input_tokens"
        | "semantic.query_instruction"
        | "semantic.query_timeout_ms"
        | "semantic.timeout_ms"
        | "shell.env_provider"
        | "storage.cache_dir"
        | "url_fetch_allow_private" => Level::Expert,
        _ => panic!("missing approved Settings level: {path}"),
    }
}

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::context::AppContext;
use crate::lsp::diagnostics::StoredDiagnostic;
use crate::lsp::manager::{PullFileOutcome, ServerAttempt, ServerAttemptResult};
use crate::lsp::registry::{resolve_server_binary, servers_for_file, ServerDef};
use crate::protocol::{RawRequest, Response};

// Hashing a large cached server can take several seconds on a slow disk, but
// an interactive inspection must return even if validation has stalled.
const CACHE_VALIDATION_WAIT: Duration = Duration::from_secs(10);

#[derive(Debug, Deserialize)]
struct LspInspectParams {
    file: String,
}

pub fn handle_lsp_inspect(req: &RawRequest, ctx: &AppContext) -> Response {
    let params = match serde_json::from_value::<LspInspectParams>(req.params.clone()) {
        Ok(params) => params,
        Err(err) => {
            return Response::error(
                &req.id,
                "invalid_request",
                format!("lsp_inspect: invalid params: {err}"),
            );
        }
    };

    let file = Path::new(&params.file);
    let validated = match ctx.validate_read_path(&req.id, req.session(), file) {
        Ok(path) => path,
        Err(resp) => return resp,
    };
    let canonical = normalize_query_path(&validated);
    let extension = canonical
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_string();

    let installer = ctx.app().installer_state();
    let cache_validation_timed_out = ctx.canonical_cache_root_opt().is_some_and(|root| {
        !installer.wait_root_validated(&root, Instant::now() + CACHE_VALIDATION_WAIT)
    });
    let config = ctx.config().clone();
    let matching_defs = servers_for_file(&canonical, &config);
    let outcomes = crate::lsp::manager::ensure_server_for_file_detailed_unlocked(
        || ctx.lsp(),
        &canonical,
        &config,
    );

    let mut diagnostics_gaps = outcomes
        .attempts
        .iter()
        .filter_map(|attempt| match &attempt.result {
            ServerAttemptResult::Ok { .. } => None,
            result => Some(serde_json::json!({
                "server_id": attempt.server_id,
                "reason": spawn_status(result),
            })),
        })
        .collect::<Vec<_>>();
    if cache_validation_timed_out {
        diagnostics_gaps.push(serde_json::json!({
            "server_id": "managed_cache",
            "reason": "cache_validation_timeout",
        }));
    }
    let mut pull_results = Vec::new();
    if !outcomes.successful.is_empty() {
        pull_results = {
            match crate::lsp::manager::pull_file_diagnostics_recovering_unlocked(
                || ctx.lsp(),
                &canonical,
                &config,
                None,
            ) {
                Ok(results) => results,
                Err(err) => {
                    crate::slog_warn!("[lsp_inspect] pull_file_diagnostics failed: {err}");
                    let server_ids = outcomes
                        .successful
                        .iter()
                        .map(|server_key| server_key.kind.id_str().to_string())
                        .collect::<Vec<_>>();
                    diagnostics_gaps.extend(pull_failure_gaps(&server_ids, &err.to_string()));
                    Vec::new()
                }
            }
        };
    }
    let diagnostics = {
        let mut lsp = ctx.lsp();
        lsp.drain_events();
        lsp.revalidate_file_pulls(&canonical, &mut pull_results);
        lsp.get_diagnostics_for_file(&canonical)
            .into_iter()
            .cloned()
            .collect::<Vec<_>>()
    };
    let pull_results_json = pull_results
        .iter()
        .map(|result| {
            if !matches!(
                &result.outcome,
                PullFileOutcome::Full { .. } | PullFileOutcome::Unchanged
            ) {
                diagnostics_gaps.push(serde_json::json!({
                    "server_id": result.server_key.kind.id_str(),
                    "reason": pull_status(&result.outcome),
                }));
            }
            serde_json::json!({
                "server_id": result.server_key.kind.id_str(),
                "workspace_root": result.server_key.root.display().to_string(),
                "status": pull_status(&result.outcome),
            })
        })
        .collect::<Vec<_>>();
    // Documents opened only to answer this query are closed again; their
    // diagnostics stay stored.
    ctx.lsp()
        .close_documents_opened_for_pulls(&canonical, &pull_results);
    let installer = installer.snapshot();
    let matching_servers: Vec<serde_json::Value> = matching_defs
        .iter()
        .map(|def| {
            inspect_server(
                def,
                outcomes
                    .attempts
                    .iter()
                    .find(|a| a.server_id == def.kind.id_str()),
                &canonical,
                &config,
                &installer.folders,
            )
        })
        .collect();

    Response::success(
        &req.id,
        serde_json::json!({
            "file": canonical.display().to_string(),
            "extension": extension,
            "project_root": config.project_root.as_ref().map(|root| root.display().to_string()),
            "experimental_lsp_ty": config.experimental_lsp_ty,
            "disabled_lsp": sorted_disabled_lsp(&config.disabled_lsp),
            "lsp_paths_extra": installer
                .folders
                .iter()
                .map(|path| path.display().to_string())
                .collect::<Vec<_>>(),
            "matching_servers": matching_servers,
            "lsp_runtime_notes": ctx.lsp().runtime_notes(),
            "pull_results": pull_results_json,
            "diagnostics_complete": diagnostics_gaps.is_empty(),
            "diagnostics_gaps": diagnostics_gaps,
            "diagnostics_count": diagnostics.len(),
            "diagnostics": diagnostics_to_json(&diagnostics),
        }),
    )
}

fn inspect_server(
    def: &ServerDef,
    attempt: Option<&ServerAttempt>,
    canonical: &Path,
    config: &crate::config::Config,
    folders: &[PathBuf],
) -> serde_json::Value {
    let workspace_root = match attempt.map(|attempt| &attempt.result) {
        Some(ServerAttemptResult::Ok { server_key }) => Some(server_key.root.clone()),
        _ => {
            def.workspace_root_for_file_with_project_root(canonical, config.project_root.as_deref())
        }
    };
    let binary_path = resolve_server_binary(def, workspace_root.as_deref(), config, folders);
    let binary_source = classify_binary_source(
        &binary_path,
        workspace_root.as_deref(),
        config.project_root.as_deref(),
        folders,
    );
    let spawn_status = attempt
        .map(|attempt| spawn_status(&attempt.result))
        .unwrap_or_else(|| "not_attempted".to_string());

    serde_json::json!({
        "id": def.kind.id_str(),
        "name": def.name,
        "kind": def.kind.id_str(),
        "extensions": def.extensions,
        "root_markers": def.root_markers,
        "binary_name": def.binary,
        "binary_names": def.binary_candidates(),
        "binary_path": binary_path.as_ref().map(|path| path.display().to_string()),
        "binary_source": binary_source,
        "workspace_root": workspace_root.as_ref().map(|path| path.display().to_string()),
        "spawn_status": spawn_status,
        "args": binary_path.as_deref().map(|path| def.spawn_args_for_binary(path)).unwrap_or_else(|| def.args.clone()),
    })
}

fn classify_binary_source(
    binary_path: &Option<PathBuf>,
    workspace_root: Option<&Path>,
    project_root: Option<&Path>,
    folders: &[PathBuf],
) -> &'static str {
    let Some(path) = binary_path else {
        return "not_found";
    };

    if let Some(root) = workspace_root {
        if path.starts_with(root.join(".venv")) || path.starts_with(root.join("venv")) {
            return "project_virtualenv";
        }
        if path.starts_with(root.join("node_modules").join(".bin")) {
            return "project_node_modules";
        }
    }
    if let Some(root) = project_root {
        if path.starts_with(root.join("node_modules").join(".bin")) {
            return "project_node_modules";
        }
    }
    if folders.iter().any(|folder| path.starts_with(folder)) {
        return "managed_install";
    }
    "path"
}

fn spawn_status(result: &ServerAttemptResult) -> String {
    match result {
        ServerAttemptResult::InProgress { .. } => {
            crate::lsp::manager::START_IN_PROGRESS_STATUS.into()
        }
        ServerAttemptResult::ProjectClosed => "project closed; reopen the project and retry".into(),
        ServerAttemptResult::NotStarted { reason } => reason.clone(),
        ServerAttemptResult::Ok { .. } => "ok".to_string(),
        ServerAttemptResult::NoRootMarker { .. } => "no_root_marker".to_string(),
        ServerAttemptResult::BinaryNotInstalled { .. } => "binary_not_installed".to_string(),
        ServerAttemptResult::SpawnFailed { reason, .. } => format!("spawn_failed: {reason}"),
    }
}

#[cfg(test)]
#[test]
fn startup_status_preserves_pending_and_existing_failure_text() {
    use crate::lsp::{registry::ServerKind, roots::ServerKey};
    let pending = ServerAttemptResult::InProgress {
        server_key: ServerKey {
            kind: ServerKind::Rust,
            root: PathBuf::from("workspace"),
        },
    };
    assert_eq!(spawn_status(&pending), "start_in_progress");
    assert_eq!(
        spawn_status(&ServerAttemptResult::NoRootMarker {
            looked_for: Vec::new()
        }),
        "no_root_marker"
    );
}

fn pull_status(outcome: &PullFileOutcome) -> String {
    match outcome {
        PullFileOutcome::Full { diagnostic_count } => {
            format!("full ({diagnostic_count} diagnostics)")
        }
        PullFileOutcome::Unchanged => "unchanged".to_string(),
        PullFileOutcome::PartialNotSupported => "partial_not_supported".to_string(),
        PullFileOutcome::PullNotSupported => "pull_not_supported".to_string(),
        PullFileOutcome::RequestFailed { reason } => format!("request_failed: {reason}"),
    }
}

fn pull_failure_gaps(server_ids: &[String], reason: &str) -> Vec<serde_json::Value> {
    server_ids
        .iter()
        .map(|server_id| {
            serde_json::json!({
                "server_id": server_id,
                "reason": format!("pull_failed: {reason}"),
            })
        })
        .collect()
}

fn diagnostics_to_json(diagnostics: &[StoredDiagnostic]) -> Vec<serde_json::Value> {
    let mut sorted: Vec<&StoredDiagnostic> = diagnostics.iter().collect();
    sorted.sort_by(|left, right| {
        left.file
            .cmp(&right.file)
            .then(left.line.cmp(&right.line))
            .then(left.column.cmp(&right.column))
            .then(left.end_line.cmp(&right.end_line))
            .then(left.end_column.cmp(&right.end_column))
            .then(left.message.cmp(&right.message))
    });

    sorted
        .into_iter()
        .map(|diagnostic| {
            serde_json::json!({
                "file": diagnostic.file.display().to_string(),
                "line": diagnostic.line,
                "column": diagnostic.column,
                "end_line": diagnostic.end_line,
                "end_column": diagnostic.end_column,
                "severity": diagnostic.severity.as_str(),
                "message": diagnostic.message,
                "code": diagnostic.code,
                "source": diagnostic.source,
            })
        })
        .collect()
}

fn sorted_disabled_lsp(disabled: &std::collections::HashSet<String>) -> Vec<String> {
    let mut values: Vec<String> = disabled.iter().cloned().collect();
    values.sort();
    values
}

fn normalize_query_path(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::inspect_server;
    use crate::config::Config;
    use crate::lsp::registry::{builtin_servers, ServerKind};
    use std::path::Path;

    #[test]
    fn dockerfile_inspection_lists_preferred_and_fallback_binaries() {
        let server = builtin_servers()
            .into_iter()
            .find(|server| server.kind == ServerKind::Dockerfile)
            .unwrap();
        let inspection = inspect_server(
            &server,
            None,
            Path::new("/tmp/app.dockerfile"),
            &Config::default(),
            &[],
        );

        assert_eq!(
            inspection["binary_names"],
            serde_json::json!(["docker-language-server", "docker-langserver"])
        );
    }

    #[test]
    fn inspection_reports_managed_binary_source() {
        let cache = tempfile::tempdir().unwrap();
        let server = builtin_servers()
            .into_iter()
            .find(|server| server.kind == ServerKind::Bash)
            .unwrap();
        let binary = cache.path().join(&server.binary);
        crate::executable_cache::write_executable(&binary, b"#!/bin/sh\nexit 0\n").unwrap();

        let inspection = inspect_server(
            &server,
            None,
            Path::new("/tmp/app.sh"),
            &Config::default(),
            &[cache.path().to_path_buf()],
        );
        assert_eq!(inspection["binary_source"], "managed_install");
        assert_eq!(inspection["binary_path"], binary.to_str().unwrap());
    }

    #[test]
    fn top_level_pull_failure_produces_incomplete_gaps() {
        let gaps = super::pull_failure_gaps(&["python".to_string()], "didOpen failed");

        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0]["server_id"], "python");
        assert_eq!(gaps[0]["reason"], "pull_failed: didOpen failed");
    }
}
#[cfg(test)]
mod push_only_tests;

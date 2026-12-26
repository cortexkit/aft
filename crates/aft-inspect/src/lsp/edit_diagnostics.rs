use super::{diagnostics::StoredDiagnostic, roots::ServerKey};
use crate::alert_state::AcceptedDiagnosticSnapshot;

/// Fresh diagnostics and any gaps in the result of a post-edit wait.
/// Pre-edit cached entries and reports without a current-content proof are never included.
#[derive(Debug, Clone, Default)]
pub struct PostEditWaitOutcome {
    /// Accepted results per language server (or other diagnostics source) and
    /// document version, including snapshots that authoritatively found the
    /// edited document clean.
    pub accepted_snapshots: Vec<AcceptedDiagnosticSnapshot>,
    /// Authoritative diagnostics flattened for the legacy response body.
    pub diagnostics: Vec<StoredDiagnostic>,
    /// Servers we expected to publish but didn't before the deadline.
    pub pending_servers: Vec<ServerKey>,
    /// Pending servers proven silent, not merely warming up or unreachable.
    pub unresponsive_servers: Vec<ServerKey>,
    /// Servers whose process exited between notification and deadline.
    pub exited_servers: Vec<ServerKey>,
    /// Server selection did not finish in time, so no server names are known.
    pub server_selection_pending: bool,
    /// Servers exist for the file, but this caller gets no analysis from them.
    pub not_for_this_caller: bool,
}

impl PostEditWaitOutcome {
    /// True if selection finished and every expected server reported a fresh result.
    pub fn complete(&self) -> bool {
        !self.server_selection_pending
            && !self.not_for_this_caller
            && self.pending_servers.is_empty()
            && self.exited_servers.is_empty()
    }
}

impl aft_edit::edit::ports::PostWriteDiagnostics for PostEditWaitOutcome {
    fn append_to(&self, result: &mut serde_json::Value) {
        let outcome = self;
        result["lsp_diagnostics"] = serde_json::json!(outcome
            .diagnostics
            .iter()
            .map(|d| {
                serde_json::json!({
                    "file": d.file.display().to_string(),
                    "line": d.line,
                    "column": d.column,
                    "end_line": d.end_line,
                    "end_column": d.end_column,
                    "severity": d.severity.as_str(),
                    "message": d.message,
                    "code": d.code,
                    "source": d.source,
                })
            })
            .collect::<Vec<_>>());

        result["lsp_complete"] = serde_json::Value::Bool(outcome.complete());

        if outcome.not_for_this_caller {
            result["lsp_status"] =
                serde_json::json!(super::server_start::NOT_FOR_THIS_CALLER_REASON);
        } else if outcome.server_selection_pending || !outcome.pending_servers.is_empty() {
            result["lsp_status"] = serde_json::json!(if outcome.unresponsive_servers.is_empty() {
                "diagnostics unknown (no authoritative response within the diagnostics budget)"
            } else {
                "diagnostics unknown (server not responding)"
            });
        }
        if !outcome.pending_servers.is_empty() {
            result["lsp_pending_servers"] = serde_json::json!(outcome
                .pending_servers
                .iter()
                .map(|key| key.kind.id_str().to_string())
                .collect::<Vec<_>>());
        }
        if !outcome.exited_servers.is_empty() {
            result["lsp_exited_servers"] = serde_json::json!(outcome
                .exited_servers
                .iter()
                .map(|key| key.kind.id_str().to_string())
                .collect::<Vec<_>>());
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::lsp::diagnostics::{DiagnosticSeverity, StoredDiagnostic};
    use crate::lsp::manager::PostEditWaitOutcome;
    use crate::lsp::registry::ServerKind;
    use crate::lsp::roots::ServerKey;
    use aft_edit::edit::WriteResult;
    use std::sync::Arc;

    #[test]
    fn pending_server_selection_reuses_unknown_status_without_inventing_server_names() {
        let outcome = PostEditWaitOutcome {
            server_selection_pending: true,
            ..Default::default()
        };
        let write =
            WriteResult::for_append(None, None, None, false, None, Some(Arc::new(outcome)), None);
        let mut reply = serde_json::json!({});
        write.append_lsp_diagnostics_to(&mut reply);
        assert_eq!(
            reply,
            serde_json::json!({
                "rolled_back": false,
                "lsp_diagnostics": [],
                "lsp_complete": false,
                "lsp_status": "diagnostics unknown (no authoritative response within the diagnostics budget)",
            })
        );
    }

    #[test]
    fn populated_edit_diagnostics_keep_the_existing_wire_shape() {
        let pending = ServerKey {
            kind: ServerKind::TypeScript(None),
            root: "root".into(),
        };
        let outcome = PostEditWaitOutcome {
            diagnostics: vec![StoredDiagnostic {
                file: "file.ts".into(),
                line: 2,
                column: 3,
                end_line: 2,
                end_column: 7,
                severity: DiagnosticSeverity::Warning,
                message: "example".into(),
                code: Some("example-code".into()),
                source: None,
            }],
            pending_servers: vec![pending.clone()],
            unresponsive_servers: vec![pending],
            exited_servers: vec![ServerKey {
                kind: ServerKind::TypeScriptNative("tsc".into()),
                root: "root".into(),
            }],
            ..Default::default()
        };
        let write =
            WriteResult::for_append(None, None, None, false, None, Some(Arc::new(outcome)), None);
        let mut reply = serde_json::json!({});
        write.append_lsp_diagnostics_to(&mut reply);
        assert_eq!(serde_json::to_string(&reply).unwrap(), concat!(
                "{\"rolled_back\":false,\"lsp_diagnostics\":[{\"file\":\"file.ts\",\"line\":2,",
                "\"column\":3,\"end_line\":2,\"end_column\":7,\"severity\":\"warning\",",
                "\"message\":\"example\",\"code\":\"example-code\",\"source\":null}],",
                "\"lsp_complete\":false,\"lsp_status\":\"diagnostics unknown (server not responding)\",",
                "\"lsp_pending_servers\":[\"typescript\"],\"lsp_exited_servers\":[\"typescript-native\"]}"
        ));
    }
}

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::context::{edit_diagnostics::PostWriteFile, AppContext};
use crate::edit::ports::PostWriteDiagnostics;
use crate::lsp::manager::PostEditWaitOutcome;

pub(super) fn wants_diagnostics(params: &Value) -> bool {
    params.get("diagnostics").and_then(Value::as_bool) == Some(true)
}

pub(super) struct PatchDiagnostics {
    file_count: usize,
    outcome: PostEditWaitOutcome,
}

impl PatchDiagnostics {
    pub(super) fn append_to(self, result: &mut Value) {
        self.outcome.append_to(result);
        result["metadata"]["lsp_file_count"] = json!(self.file_count);
    }
}

pub(super) fn collect<'a>(
    ctx: &AppContext,
    params: &Value,
    final_writes: impl ExactSizeIterator<Item = (PostWriteFile<'a>, &'a str)> + Clone,
) -> Option<PatchDiagnostics> {
    let wait_ms = params
        .get("wait_ms")
        .and_then(Value::as_u64)
        .unwrap_or(3000)
        .min(10_000);
    let deadline = Instant::now() + Duration::from_millis(wait_ms);
    let file_count = final_writes.len();
    let ready = file_count <= 1 || {
        let documents: Vec<_> = final_writes
            .clone()
            .map(|(file, content)| (file.document_path(), content))
            .collect();
        ctx.lsp_prime_patch_diagnostics(&documents, deadline)
    };
    let mut combined = None;
    for (file, content) in final_writes {
        // If the initial sync did not finish, keep using the existing
        // fire-and-forget path without returning diagnostics for half the patch.
        let remaining = if ready {
            deadline.saturating_duration_since(Instant::now())
        } else {
            Duration::ZERO
        };
        let file = ctx.lsp_collect_post_write(file, content, remaining);
        let all: &mut PostEditWaitOutcome = combined.get_or_insert_with(Default::default);
        all.diagnostics.extend(file.diagnostics);
        all.server_selection_pending |= file.server_selection_pending;
        all.not_for_this_caller |= file.not_for_this_caller;
        for (servers, additional) in [
            (&mut all.pending_servers, file.pending_servers),
            (&mut all.unresponsive_servers, file.unresponsive_servers),
            (&mut all.exited_servers, file.exited_servers),
        ] {
            for server in additional {
                if !servers
                    .iter()
                    .any(|known| known.kind.id_str() == server.kind.id_str())
                {
                    servers.push(server);
                }
            }
        }
    }
    combined.map(|outcome| PatchDiagnostics {
        file_count,
        outcome,
    })
}

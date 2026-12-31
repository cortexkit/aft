use super::AppContext;
use crate::lsp::manager::PostEditWaitOutcome;
use std::{
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

/// A completed write's disk identity and optional link path used to identify the language.
#[derive(Clone, Copy)]
pub struct PostWriteFile<'a> {
    disk: &'a Path,
    link: Option<&'a Path>,
    requested: &'a Path,
}

impl<'a> PostWriteFile<'a> {
    pub fn new(disk: &'a Path, link: Option<&'a Path>, requested: &'a Path) -> Self {
        Self {
            disk,
            link,
            requested,
        }
    }

    pub fn document_path(self) -> &'a Path {
        self.link
            .filter(|link| {
                // A link may have been moved or retargeted since the write.
                std::fs::canonicalize(link)
                    .is_ok_and(|target| crate::path_identity::normalize_path(&target) == self.disk)
            })
            .unwrap_or(self.disk)
    }
}

impl AppContext {
    /// Notify LSP servers that a file was written.
    /// A busy manager queues the change rather than dropping it.
    pub fn lsp_notify_file_changed(&self, file_path: &Path, content: &str) {
        let captured_at = Instant::now();
        let config = self.config();
        crate::lsp::pending_changes::send_or_queue_lsp_change(
            &self.lsp_manager,
            &self.lsp_pending_change_slot,
            Arc::clone(&config),
            |lsp| {
                if let Err(err) =
                    lsp.notify_captured_file_change(file_path, content, &config, captured_at, false)
                {
                    crate::slog_warn!("sync error for {}: {err}", file_path.display());
                }
            },
            |pending| pending.queue_document(file_path, false),
        );
    }

    /// Post-write LSP hook: notify server and optionally collect diagnostics.
    ///
    /// This is the single call site for all command handlers after `write_format_validate`.
    /// Behavior:
    /// - When `diagnostics: true` is in `params`, notifies the server, waits
    ///   until matching diagnostics arrive or the timeout expires, and returns
    ///   `Some(outcome)` with the verified-fresh diagnostics + per-server
    ///   status.
    /// - When `diagnostics: false` (or absent), just notifies (fire-and-forget)
    ///   and returns `None`. Callers must NOT wrap this in `Some(...)`; the
    ///   `None` is what tells the response builder to omit the LSP fields
    ///   entirely (preserves the no-diagnostics-requested response shape).
    ///
    /// v0.17.3: default `wait_ms` raised from 1500 to 3000 because real-world
    /// tsserver re-analysis on monorepo files routinely takes 2-5s. Still
    /// capped at 10000ms.
    pub fn lsp_post_write(
        &self,
        file: PostWriteFile<'_>,
        content: &str,
        params: &serde_json::Value,
    ) -> Option<Arc<dyn crate::edit::ports::PostWriteDiagnostics + Send + Sync>> {
        let _phase = crate::logging::time_edit_phase(crate::logging::EditPhase::Lsp);
        let wants_diagnostics = params
            .get("diagnostics")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        let custom_markers = self.custom_lsp_root_markers();
        if let Some(file_paths) = Self::multi_file_write_paths(params) {
            self.add_pending_tier2_paths(file_paths);
        } else {
            self.add_pending_tier2_paths([file.disk.to_path_buf()]);
        }

        if !wants_diagnostics {
            if let Some(file_paths) = Self::multi_file_write_paths(params) {
                self.notify_watched_config_files(&file_paths);
            } else if let Some(config_events) =
                Self::watched_file_events_from_params(params, &custom_markers)
            {
                self.notify_watched_config_events(&config_events);
            }
            self.lsp_notify_file_changed(file.document_path(), content);
            return None;
        }

        let wait_ms = params
            .get("wait_ms")
            .and_then(|v| v.as_u64())
            .unwrap_or(3000)
            .min(10_000); // Cap at 10 seconds to prevent hangs from adversarial input

        if let Some(file_paths) = Self::multi_file_write_paths(params) {
            return self
                .lsp_post_multi_file_write(file, content, &file_paths, params)
                .map(
                    |outcome| -> Arc<dyn crate::edit::ports::PostWriteDiagnostics + Send + Sync> {
                        Arc::new(outcome)
                    },
                );
        }

        if let Some(config_events) = Self::watched_file_events_from_params(params, &custom_markers)
        {
            self.notify_watched_config_events(&config_events);
        }

        Some(Arc::new(self.lsp_collect_post_write(
            file,
            content,
            Duration::from_millis(wait_ms),
        )))
    }

    pub fn lsp_collect_post_write(
        &self,
        file: PostWriteFile<'_>,
        content: &str,
        timeout: Duration,
    ) -> PostEditWaitOutcome {
        let mut outcome =
            self.lsp_notify_and_collect_diagnostics(file.document_path(), content, timeout);
        if file.link.is_some() {
            // Keep the accepted snapshots keyed by disk identity. Only the
            // flattened diagnostics shown to the caller use their spelling.
            for diagnostic in &mut outcome.diagnostics {
                if diagnostic.file == file.disk {
                    diagnostic.file = file.requested.to_path_buf();
                }
            }
        }
        outcome
    }
}

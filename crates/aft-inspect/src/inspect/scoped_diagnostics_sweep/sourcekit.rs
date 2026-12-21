use super::*;
use crate::lsp::client::ServerInstanceId;
use crate::lsp::manager::LspManager;

pub(super) struct IndexCertificates(HashMap<ServerKey, Option<(ServerInstanceId, Option<u64>)>>);

impl IndexCertificates {
    pub(super) fn capture(lsp: &LspManager, involved: &HashSet<ServerKey>) -> Self {
        Self(
            involved
                .iter()
                .filter(|key| key.kind == ServerKind::SourceKit)
                .map(|key| (key.clone(), lsp.sourcekit_index_certificate(key)))
                .collect(),
        )
    }

    pub(super) fn finish(
        self,
        ctx: &dyn DiagnosticsHost,
        selected: &[(PathBuf, Vec<ServerKey>)],
        sweep: &mut ScopedSweep,
    ) {
        if self.0.is_empty() {
            return;
        }
        ctx.forward_queued_watcher_changes();
        let manager = ctx.lsp_manager();
        let mut lsp = manager.lock();
        lsp.deliver_pending_watched_backlog();
        lsp.drain_events();
        let stale: HashSet<_> = self
            .0
            .into_iter()
            .filter_map(|(key, before)| {
                let after = lsp.sourcekit_index_certificate(&key)?;
                match (before, after) {
                    (_, (_, None)) => Some(key),
                    (None | Some((_, Some(0))), (_, Some(0))) => None,
                    (before, after) => (before != Some(after)).then_some(key),
                }
            })
            .collect();
        for (file, keys) in selected {
            for key in keys.iter().filter(|key| stale.contains(*key)) {
                // A pull of the current file can still use an older dependency
                // module. If the index changed during the sweep, retry rather
                // than certifying reports collected before it finished.
                sweep.requested_reports.insert(
                    (file.clone(), key.clone()),
                    Err(analysis_progress_pending_reason()),
                );
            }
        }
    }
}

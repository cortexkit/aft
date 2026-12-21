use super::*;
use crate::lsp::client::ServerInstanceId;
use crate::lsp::manager::LspManager;

pub(super) struct IndexCertificates(HashMap<ServerKey, (ServerInstanceId, Option<u64>)>);

impl IndexCertificates {
    pub(super) fn capture(lsp: &LspManager, involved: &HashSet<ServerKey>) -> Self {
        Self(
            involved
                .iter()
                .filter(|key| key.kind == ServerKind::SourceKit)
                .filter_map(|key| {
                    lsp.sourcekit_index_certificate(key)
                        .map(|state| (key.clone(), state))
                })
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
                (after.1.is_none() || after != before).then_some(key)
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

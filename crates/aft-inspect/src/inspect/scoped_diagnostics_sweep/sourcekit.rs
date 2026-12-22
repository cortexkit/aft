use super::*;
use crate::lsp::client::ServerInstanceId;
use crate::lsp::manager::{watched_freshness::SourceKitLegacyWait, LspManager};

pub(super) struct IndexCertificates {
    before: HashMap<ServerKey, Option<(ServerInstanceId, Option<u64>)>>,
    legacy_waits: HashMap<ServerKey, SourceKitLegacyWait>,
}

impl IndexCertificates {
    pub(super) fn synchronize(
        ctx: &dyn DiagnosticsHost,
        selected: &[(PathBuf, Vec<ServerKey>)],
        deadline: Instant,
    ) {
        let keys: HashSet<_> = selected
            .iter()
            .flat_map(|(_, keys)| keys)
            .filter(|key| key.kind == ServerKind::SourceKit)
            .collect();
        if keys.is_empty() {
            return;
        }
        let manager = ctx.lsp_manager();
        let started: Vec<_> = {
            let mut lsp = manager.lock();
            lsp.deliver_pending_watched_backlog();
            lsp.drain_events();
            keys.into_iter()
                .filter_map(|key| {
                    (Instant::now() < deadline && !cancellation_requested())
                        .then(|| lsp.begin_sourcekit_sync(key).map(|request| (key, request)))
                        .flatten()
                })
                .collect()
        };
        for (key, started) in started {
            let reply = started.wait(deadline);
            ctx.forward_queued_watcher_changes();
            manager.lock().finish_sourcekit_sync(key, reply);
        }
    }

    pub(super) fn capture(lsp: &LspManager, involved: &HashSet<ServerKey>) -> Self {
        let keys = || {
            involved
                .iter()
                .filter(|key| key.kind == ServerKind::SourceKit)
        };
        Self {
            before: keys()
                .map(|key| (key.clone(), lsp.sourcekit_index_certificate(key)))
                .collect(),
            legacy_waits: keys()
                .filter_map(|key| {
                    lsp.sourcekit_legacy_wait(key)
                        .map(|stamp| (key.clone(), stamp))
                })
                .collect(),
        }
    }

    pub(super) fn finish(
        mut self,
        ctx: &dyn DiagnosticsHost,
        selected: &[(PathBuf, Vec<ServerKey>)],
        sweep: &mut ScopedSweep,
    ) {
        if self.before.is_empty() {
            return;
        }
        let manager = ctx.lsp_manager();
        let deadline = sweep.deadline.unwrap_or_else(Instant::now);
        let lsp = loop {
            ctx.forward_queued_watcher_changes();
            let mut lsp = manager.lock();
            lsp.deliver_pending_watched_backlog();
            lsp.drain_events();
            if cancellation_requested() {
                break lsp;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                for (key, stamp) in self.legacy_waits {
                    if lsp.finish_sourcekit_legacy_wait(&key, stamp) {
                        self.before
                            .insert(key.clone(), lsp.sourcekit_index_certificate(&key));
                    }
                }
                break lsp;
            }
            if !self
                .legacy_waits
                .iter()
                .any(|(key, stamp)| lsp.sourcekit_legacy_wait(key) == Some(*stamp))
            {
                break lsp;
            }
            // A new cycle can certify the edit. Use the legacy fallback only
            // if the edit and the observed progress stay unchanged for the wait.
            drop(lsp);
            std::thread::sleep(POLL_INTERVAL.min(remaining));
        };
        let stale: HashSet<_> = self
            .before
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

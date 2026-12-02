use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Instant;

use crate::watcher_backend::watch_repair::WatchRepair;
use crate::watcher_filter::RescanReason;

use super::{PreparedGitignoreRebuild, WatcherDrainPhase};

#[derive(Debug)]
pub(crate) struct WatcherDrainSliceState {
    pub(crate) configure_generation: u64,
    /// Content identity of the configuration this continuation was built
    /// under. A lifecycle-only generation change (route unbind/rebind with an
    /// equivalent config) preserves the continuation by rebasing it onto the
    /// new generation; a content change discards it (the new configuration
    /// rebuilds artifacts wholesale).
    pub(crate) configure_content_generation: u64,
    pub(crate) phase: WatcherDrainPhase,
    /// Distinguishes a failed LSP lock attempt from entering that phase after
    /// an earlier phase used up the slice budget.
    pub(crate) lsp_diagnostics_lock_contended: bool,
    pub(crate) pending_paths: VecDeque<PathBuf>,
    pub(crate) ignore_changed: bool,
    pub(crate) ignore_refresh_due: Option<Instant>,
    pub(crate) ignore_changed_paths: Vec<PathBuf>,
    pub(crate) ignore_changed_path_count: usize,
    pub(crate) rescan_required: bool,
    pub(crate) rescan_ignore_checked: bool,
    pub(crate) ignore_scan: Option<crossbeam_channel::Receiver<PreparedGitignoreRebuild>>,
    pub(crate) rescan_reason: RescanReason,
    pub(crate) watch_repair: Option<(u64, WatchRepair)>,
    pub(crate) native_watch_loss: Option<(u64, u64)>,
    pub(crate) status_changed: bool,
    pub(crate) scheduler_changed_path_count: usize,
    pub(crate) semantic_refresh_paths: Vec<PathBuf>,
    pub(crate) path_slice_count: usize,
}

impl WatcherDrainSliceState {
    pub(crate) fn new(configure_generation: u64, configure_content_generation: u64) -> Self {
        Self {
            configure_generation,
            configure_content_generation,
            phase: WatcherDrainPhase::Collect,
            lsp_diagnostics_lock_contended: false,
            pending_paths: VecDeque::new(),
            ignore_changed: false,
            ignore_refresh_due: None,
            ignore_changed_paths: Vec::new(),
            ignore_changed_path_count: 0,
            rescan_required: false,
            rescan_ignore_checked: false,
            ignore_scan: None,
            rescan_reason: RescanReason::Unknown,
            watch_repair: None,
            native_watch_loss: None,
            status_changed: false,
            scheduler_changed_path_count: 0,
            semantic_refresh_paths: Vec::new(),
            path_slice_count: 0,
        }
    }

    pub(crate) fn retire_ignored_paths(&mut self, keep: &impl Fn(&PathBuf) -> bool) -> usize {
        let mut dropped = 0;
        let before = self.pending_paths.len();
        self.pending_paths.retain(keep);
        dropped += before - self.pending_paths.len();
        if let WatcherDrainPhase::Apply {
            paths, remaining, ..
        } = &mut self.phase
        {
            // The deque rotates processed paths behind the unprocessed prefix.
            // Preserve that boundary when retiring a continuation between slices.
            let mut position = 0;
            let mut remaining_kept = 0;
            let before = paths.len();
            paths.retain(|path| {
                let retain = keep(path);
                if position < *remaining && retain {
                    remaining_kept += 1;
                }
                position += 1;
                retain
            });
            *remaining = remaining_kept;
            dropped += before - paths.len();
        }
        let before = self.semantic_refresh_paths.len();
        self.semantic_refresh_paths.retain(keep);
        dropped + before - self.semantic_refresh_paths.len()
    }

    pub(crate) fn has_pending_work(&self) -> bool {
        !matches!(self.phase, WatcherDrainPhase::Collect)
            || !self.pending_paths.is_empty()
            || self.ignore_changed
            || self.rescan_required
    }
}

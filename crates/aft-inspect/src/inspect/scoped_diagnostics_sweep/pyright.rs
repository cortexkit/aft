use super::*;
use crate::lsp::manager::{watched_freshness::PyrightRefresh, LspManager};
use crate::lsp::roots::project_folder_for_file;
use parking_lot::Mutex;

// An input walk can use up to 250 ms. Leave it that time plus room to
// collect the replies when the diagnostic wait reaches its cutoff.
const FINAL_INPUT_CHECK_RESERVE: Duration = Duration::from_millis(300);

fn before_final_input_check(deadline: Instant) -> Instant {
    deadline
        .checked_sub(FINAL_INPUT_CHECK_RESERVE)
        .unwrap_or(deadline)
}

#[derive(Default)]
pub(super) struct Refreshes {
    ready: HashMap<ServerKey, (PyrightRefresh, usize)>,
    failed: HashSet<ServerKey>,
}

impl Refreshes {
    pub(super) fn prepare(
        manager: &Mutex<LspManager>,
        selected: &[(PathBuf, Vec<ServerKey>)],
        project_root: &Path,
        approved_folders: &[PathBuf],
        deadline: Instant,
    ) -> Self {
        let mut refreshes = Self::default();
        let mut selected_counts = HashMap::new();
        for key in selected
            .iter()
            .flat_map(|(_, keys)| keys)
            .filter(|key| key.kind == ServerKind::Python)
        {
            *selected_counts.entry(key).or_insert(0) += 1;
        }
        for (key, selected_count) in selected_counts {
            let boundary = project_folder_for_file(&key.root, Some(project_root), approved_folders);
            match PyrightRefresh::prepare(
                manager,
                key,
                boundary.as_deref().unwrap_or(&key.root),
                before_final_input_check(deadline),
            ) {
                Ok(Some(refresh)) => {
                    refreshes
                        .ready
                        .insert(key.clone(), (refresh, selected_count));
                }
                Ok(None) => {}
                Err(error) => {
                    crate::slog_debug!(
                        "could not refresh Pyright in {}: {error}",
                        key.root.display()
                    );
                    refreshes.failed.insert(key.clone());
                }
            }
        }
        refreshes
    }

    pub(super) fn work_deadline(&self, deadline: Instant) -> Instant {
        if self.ready.is_empty() {
            deadline
        } else {
            before_final_input_check(deadline)
        }
    }

    pub(super) fn pulls_answered(
        &self,
        key: &ServerKey,
        pulled: &[(PathBuf, ServerKey, PulledReport)],
    ) -> bool {
        self.ready.get(key).is_some_and(|(_, selected_count)| {
            pulled
                .iter()
                .filter(|(_, producer, _)| producer == key)
                .count()
                == *selected_count
        })
    }

    pub(super) fn failed(&self, key: &ServerKey) -> bool {
        self.failed.contains(key)
    }

    pub(super) fn finish(
        self,
        manager: &Mutex<LspManager>,
        selected: &[(PathBuf, Vec<ServerKey>)],
        sweep: &mut ScopedSweep,
    ) {
        for (file, keys) in selected {
            for key in keys.iter().filter(|key| self.failed(key)) {
                sweep
                    .requested_reports
                    .insert((file.clone(), key.clone()), Err(no_publish_reason().into()));
            }
        }
        if self.ready.is_empty() {
            return;
        }
        for (key, (refresh, selected_count)) in self.ready {
            let inputs_current = sweep
                .deadline
                .is_some_and(|deadline| refresh.inputs_still_current(&key, deadline));
            let mut lsp = manager.lock();
            let current = inputs_current && refresh.is_current(&lsp, &key);
            let mut answered = false;
            for (file, _) in selected.iter().filter(|(_, keys)| keys.contains(&key)) {
                let report_key = (file.clone(), key.clone());
                if !current {
                    sweep
                        .requested_reports
                        .insert(report_key, Err(no_publish_reason().into()));
                } else if let Some(report) = sweep.requested_reports.get(&report_key) {
                    answered |= report.is_ok();
                } else if !sweep.unanswered.contains_key(file) {
                    answered |= lsp.has_authoritative_report_for_file_matching(file, |candidate| {
                        candidate == &key
                    });
                }
            }
            if !sweep.not_examined.values().any(|producer| producer == &key) {
                sweep
                    .pyright_expected_pulls
                    .insert(key.clone(), selected_count);
            }
            if !inputs_current {
                refresh.invalidate(&mut lsp, &key);
            } else if answered {
                refresh.remember(&mut lsp, &key);
            }
        }
    }
}

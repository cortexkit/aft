use std::path::{Component, Path, PathBuf};

use crate::watcher_backend::counters::{WatcherCounters, WatcherIntakeCounts};

use super::watcher_path_is_high_churn_infra;

enum Resolution {
    FullPath,
    Parent,
}

fn resolve_watcher_path(path: &Path) -> Option<(PathBuf, Resolution)> {
    #[cfg(all(target_os = "linux", test))]
    crate::watcher_backend::block_path_resolution_for_test(path);
    if let Ok(canonical) = std::fs::canonicalize(path) {
        return Some((canonical, Resolution::FullPath));
    }
    let parent = path.parent()?;
    let name = path.file_name()?;
    std::fs::canonicalize(parent)
        .ok()
        .map(|canonical_parent| (canonical_parent.join(name), Resolution::Parent))
}

pub(super) fn canonicalize_watcher_path(path: PathBuf) -> PathBuf {
    resolve_watcher_path(&path).map_or(path, |(resolved, _)| resolved)
}

/// The names one event path stands for: the path resolved whole, and the
/// event's own name in its resolved folder when that is another path. The two
/// differ when a rename changed only the letter case, on a filesystem that
/// finds the file by either name, and when the name is a symlink now. The
/// index may still hold the event's own name, and other readers know control
/// files such as Git's `HEAD` by their resolved name.
pub(super) fn watcher_path_names(path: PathBuf) -> impl Iterator<Item = PathBuf> {
    let resolved = canonicalize_watcher_path(path.clone());
    let own = own_name(&path, &resolved);
    std::iter::once(resolved).chain(own)
}

fn own_name(raw: &Path, resolved: &Path) -> Option<PathBuf> {
    // The system reports most paths resolved already, which needs no further
    // system call.
    if raw == resolved {
        return None;
    }
    let own = std::fs::canonicalize(raw.parent()?)
        .ok()?
        .join(raw.file_name()?);
    (own != resolved).then_some(own)
}

#[derive(Default)]
pub(super) struct Intake {
    pub(super) attachment_root: Option<PathBuf>,
    pub(super) batch: Batch,
}

#[derive(Default)]
pub(super) struct Batch {
    counts: WatcherIntakeCounts,
    raw_skip_miss_sample: Option<PathBuf>,
}

impl Intake {
    /// Skips a changed path inside a high-churn folder. The last part is left
    /// to the filter: a file can be called `target` too.
    pub(super) fn skip_inside_high_churn(&mut self, root: &Path, raw: &Path) -> bool {
        raw.parent()
            .is_some_and(|parent| self.skip_high_churn(root, parent))
    }

    pub(super) fn skip_high_churn(&mut self, root: &Path, raw: &Path) -> bool {
        let skip = raw
            .strip_prefix(root)
            .is_ok_and(watcher_path_is_high_churn_infra);
        if skip {
            self.batch.counts.raw_high_churn_skips += 1;
        }
        skip
    }

    /// See [`watcher_path_names`].
    pub(super) fn names(
        &mut self,
        root: &Path,
        raw: PathBuf,
    ) -> impl Iterator<Item = PathBuf> + use<> {
        let resolved = self.canonicalize(root, raw.clone());
        let own = own_name(&raw, &resolved);
        std::iter::once(resolved).chain(own)
    }

    pub(super) fn canonicalize(&mut self, root: &Path, raw: PathBuf) -> PathBuf {
        let Some((resolved, outcome)) = resolve_watcher_path(&raw) else {
            self.batch.counts.canonicalize_unresolved += 1;
            return raw;
        };
        match outcome {
            Resolution::FullPath => self.batch.counts.canonicalize_full_hits += 1,
            Resolution::Parent => self.batch.counts.canonicalize_parent_fallbacks += 1,
        }
        // Test the resolved spelling against the attachment, not the configured
        // alias. A suffix symlink can also produce a candidate, so the count
        // alone does not establish that the incoming root spelling differed.
        let resolved_root = self.attachment_root.as_deref().unwrap_or(root);
        if resolved.strip_prefix(resolved_root).is_ok_and(|relative| {
            relative.components().any(|component| {
                matches!(component, Component::Normal(name) if name == "target" || name == "node_modules")
            })
        }) {
            self.batch.counts.raw_skip_miss_candidates += 1;
            if self.batch.raw_skip_miss_sample.is_none() {
                self.batch.raw_skip_miss_sample = Some(raw);
            }
        }
        resolved
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::watcher_filter::{
        raw_event_channel, watcher_dispatch_channel, RescanReason, WatcherDispatchEvent,
        WatcherFilterConfig, WatcherFilterThread,
    };
    use std::sync::{atomic::AtomicBool, atomic::AtomicU64, Arc, RwLock};

    fn filter(
        root: &Path,
    ) -> (
        WatcherFilterThread,
        crossbeam_channel::Receiver<WatcherDispatchEvent>,
    ) {
        let (tx, rx) = watcher_dispatch_channel();
        let thread = WatcherFilterThread::new(
            WatcherFilterConfig::new(root.to_path_buf(), None),
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(0)),
            tx,
            Arc::new(AtomicBool::new(false)),
        );
        (thread, rx)
    }

    #[cfg(unix)]
    #[test]
    fn watcher_intake_counters_report_resolution_and_first_alias_sample() {
        let temp = tempfile::tempdir().unwrap();
        let temp_root = temp.path().canonicalize().unwrap();
        let attachment_root = temp_root.join("checkout");
        let configured_root = temp_root.join("configured");
        let raw_alias = temp_root.join("alias");
        std::fs::create_dir_all(attachment_root.join("target")).unwrap();
        std::fs::create_dir_all(attachment_root.join("node_modules")).unwrap();
        for path in ["source.rs", "target/output.o", "node_modules/package.js"] {
            std::fs::write(attachment_root.join(path), "").unwrap();
        }
        std::os::unix::fs::symlink(&attachment_root, &configured_root).unwrap();
        std::os::unix::fs::symlink(&attachment_root, &raw_alias).unwrap();
        let (mut filter, _rx) = filter(&configured_root);
        let (raw_tx, raw_rx) = raw_event_channel();
        raw_tx.set_attachment_root(&attachment_root);
        filter.intake.attachment_root = raw_rx.attachment_root().map(Path::to_path_buf);

        let first_candidate = raw_alias.join("target/output.o");
        assert!(filter.push_raw_paths(vec![
            configured_root.join("target/output.o"),
            configured_root.join("source.rs"),
            configured_root.join("deleted.rs"),
            configured_root.join("gone/deleted.rs"),
            first_candidate.clone(),
            raw_alias.join("node_modules/package.js"),
            configured_root.join("source.rs"),
        ]));
        assert_eq!(filter.raw_paths.len(), 5, "dedup must not affect counts");
        assert_eq!(
            filter.intake.batch.counts,
            WatcherIntakeCounts {
                raw_high_churn_skips: 1,
                canonicalize_full_hits: 4,
                canonicalize_parent_fallbacks: 1,
                canonicalize_unresolved: 1,
                raw_skip_miss_candidates: 2,
            }
        );
        assert_eq!(
            filter.intake.batch.raw_skip_miss_sample.as_deref(),
            Some(first_candidate.as_path())
        );
        assert!(filter.flush_pending());
        assert_eq!(filter.intake.batch.occurrences(), 0);
        assert_eq!(filter.intake.batch.raw_skip_miss_sample, None);
        let health = serde_json::to_value(filter.config.counters.snapshot()).unwrap();
        assert_eq!(health["intake_raw_high_churn_skips_total"], 1);
        assert_eq!(health["intake_canonicalize_paths_total"], 6);
        assert_eq!(health["intake_canonicalize_full_hits_total"], 4);
        assert_eq!(health["intake_canonicalize_parent_fallbacks_total"], 1);
        assert_eq!(health["intake_canonicalize_unresolved_total"], 1);
        assert_eq!(health["intake_raw_skip_miss_candidates_total"], 2);
    }

    #[test]
    fn watcher_intake_counters_survive_empty_flush_and_overflow() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("source.rs");
        std::fs::write(&source, "").unwrap();
        let (mut filter, dispatch_rx) = filter(&root);
        assert!(filter.push_raw_paths(vec![root.join("target/output.o")]));
        assert!(filter.flush_deadline.is_none());
        assert!(filter.flush_pending());
        assert!(dispatch_rx.is_empty());
        assert_eq!(
            filter
                .config
                .counters
                .intake_totals()
                .intake_raw_high_churn_skips_total,
            1
        );

        assert!(filter.push_raw_paths(vec![source]));
        let (raw_tx, raw_rx) = raw_event_channel();
        raw_tx
            .send(Ok(notify::Event::new(notify::EventKind::Other)
                .set_flag(notify::event::Flag::Rescan)
                .set_info(super::super::raw_inbox::RAW_INBOX_OVERFLOW_INFO)))
            .unwrap();
        drop(raw_tx);
        filter.run_until_stopped(raw_rx);
        assert_eq!(
            dispatch_rx.try_recv().unwrap(),
            WatcherDispatchEvent::RescanRequired(RescanReason::UserDropped)
        );
        assert!(filter.raw_paths.is_empty());
        let totals = filter.config.counters.intake_totals();
        assert_eq!(totals.intake_canonicalize_full_hits_total, 1);
        assert_eq!(totals.intake_raw_high_churn_skips_total, 1);
        assert_eq!(filter.intake.batch.occurrences(), 0);
    }
}

impl Batch {
    pub(super) fn occurrences(&self) -> u64 {
        self.counts.raw_high_churn_skips + self.counts.canonicalize_paths()
    }

    pub(super) fn publish(&self, counters: &WatcherCounters) {
        counters.note_intake_batch(self.counts);
    }

    pub(super) fn log(
        &self,
        root: &Path,
        attachment_root: Option<&Path>,
        end: &str,
        paths_after_gitignore: Option<usize>,
    ) {
        if self.occurrences() == 0 {
            return;
        }
        let counts = self.counts;
        log::debug!(
            "watcher intake batch: end={end} configured_root={root:?} attachment_root={attachment_root:?} paths_after_gitignore={paths_after_gitignore:?} raw_high_churn_skips={} canonicalize_paths={} canonicalize_full_hits={} canonicalize_parent_fallbacks={} canonicalize_unresolved={} raw_skip_miss_candidates={} raw_skip_miss_sample={:?}",
            counts.raw_high_churn_skips,
            counts.canonicalize_paths(),
            counts.canonicalize_full_hits,
            counts.canonicalize_parent_fallbacks,
            counts.canonicalize_unresolved,
            counts.raw_skip_miss_candidates,
            self.raw_skip_miss_sample,
        );
    }
}

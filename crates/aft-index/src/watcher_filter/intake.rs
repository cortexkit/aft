use std::collections::{HashMap, HashSet};
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use notify::event::ModifyKind;
use notify::EventKind;

use crate::watcher_backend::counters::{WatcherCounters, WatcherIntakeCounts};

use super::{watcher_path_is_high_churn_infra, WATCHER_FLUSH_WINDOW};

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
    window: Window,
}

/// What the current flush window has looked up already. A copied file reports
/// several events, and each folder of a copied tree arrives both with its
/// parent and on its own.
#[derive(Default)]
struct Window {
    /// When the first entry was added.
    since: Option<Instant>,
    /// The names of paths that existed, by the path the system reported.
    names: HashMap<PathBuf, Names>,
    /// Folders whose entries were all read.
    listed: HashSet<PathBuf>,
}

/// See [`watcher_path_names`].
#[derive(Clone)]
struct Names {
    resolved: PathBuf,
    own: Option<PathBuf>,
}

impl Window {
    fn add(&mut self) -> &mut Self {
        self.since.get_or_insert_with(Instant::now);
        self
    }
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
        let names = if let Some(names) = self.window.names.get(&raw).cloned() {
            self.count(root, &raw, &names.resolved, &Resolution::FullPath);
            names
        } else {
            let (resolved, outcome) = self.resolve(root, &raw);
            let names = Names {
                own: own_name(&raw, &resolved),
                resolved,
            };
            // A path that is missing now can appear as a link to anywhere
            // without a removal before it.
            if matches!(outcome, Some(Resolution::FullPath)) {
                self.window.add().names.insert(raw, names.clone());
            }
            names
        };
        std::iter::once(names.resolved).chain(names.own)
    }

    /// Takes note of an event before its paths are looked up. A link or folder
    /// can only be replaced after it was removed or renamed, so any event that
    /// may stand for that makes the window's answers unusable: they decide
    /// which paths belong to the project. The window ends with its flush, or by
    /// time while no batch waits for one.
    pub(super) fn note_event(&mut self, kind: &EventKind, batch_pending: bool) {
        let keeps_names = matches!(
            kind,
            EventKind::Access(_)
                | EventKind::Create(_)
                | EventKind::Modify(ModifyKind::Data(_) | ModifyKind::Metadata(_))
        );
        let old = !batch_pending
            && self
                .window
                .since
                .is_some_and(|since| since.elapsed() >= WATCHER_FLUSH_WINDOW);
        if !keeps_names || old {
            self.forget_window();
        }
    }

    pub(super) fn forget_window(&mut self) {
        self.window = Window::default();
    }

    /// Notes that every entry of `folder` was read.
    pub(super) fn note_listed(&mut self, folder: PathBuf) {
        self.window.add().listed.insert(folder);
    }

    pub(super) fn was_listed(&self, folder: &Path) -> bool {
        self.window.listed.contains(folder)
    }

    /// The path as it is now, whatever the window knows.
    pub(super) fn canonicalize(&mut self, root: &Path, raw: PathBuf) -> PathBuf {
        self.resolve(root, &raw).0
    }

    fn resolve(&mut self, root: &Path, raw: &Path) -> (PathBuf, Option<Resolution>) {
        let Some((resolved, outcome)) = resolve_watcher_path(raw) else {
            self.batch.counts.canonicalize_unresolved += 1;
            return (raw.to_path_buf(), None);
        };
        self.count(root, raw, &resolved, &outcome);
        (resolved, Some(outcome))
    }

    fn count(&mut self, root: &Path, raw: &Path, resolved: &Path, outcome: &Resolution) {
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
                self.batch.raw_skip_miss_sample = Some(raw.to_path_buf());
            }
        }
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

    /// Each event of a path looks its name up in the window first. Replacing
    /// the path by a link ends that, whichever way it is reported.
    #[cfg(unix)]
    #[test]
    fn a_link_swapped_in_the_window_is_resolved_again() {
        use notify::event::{CreateKind, DataChange, RemoveKind, RenameMode};
        let removed = EventKind::Remove(RemoveKind::Any);
        let renamed = EventKind::Modify(ModifyKind::Name(RenameMode::To));
        let unclear = EventKind::Any;
        for swapped in [removed, renamed, unclear] {
            let temp = tempfile::tempdir().unwrap();
            let base = temp.path().canonicalize().unwrap();
            let root = base.join("project");
            let outside = base.join("outside");
            for folder in [&root.join("inside"), &outside] {
                std::fs::create_dir_all(folder).unwrap();
                std::fs::write(folder.join("file.rs"), "").unwrap();
            }
            let link = root.join("link");
            std::os::unix::fs::symlink(root.join("inside"), &link).unwrap();
            let raw = link.join("file.rs");
            let mut intake = Intake::default();
            let names = |intake: &mut Intake| intake.names(&root, raw.clone()).collect::<Vec<_>>();
            assert_eq!(names(&mut intake), [root.join("inside/file.rs")]);

            std::fs::remove_file(&link).unwrap();
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            intake.note_event(
                &EventKind::Modify(ModifyKind::Data(DataChange::Content)),
                true,
            );
            assert_eq!(
                names(&mut intake),
                [root.join("inside/file.rs")],
                "a second event in the window needs no lookup"
            );

            intake.note_event(&swapped, true);
            intake.note_event(&EventKind::Create(CreateKind::Any), true);
            assert_eq!(names(&mut intake), [outside.join("file.rs")]);
        }
    }

    /// A path that is missing can appear as a link without any removal.
    #[cfg(unix)]
    #[test]
    fn a_missing_path_is_looked_up_again() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::write(root.join("target.rs"), "").unwrap();
        let late = root.join("late.rs");
        let mut intake = Intake::default();
        let names = |intake: &mut Intake| intake.names(&root, late.clone()).collect::<Vec<_>>();
        assert_eq!(names(&mut intake), [late.clone()]);
        std::os::unix::fs::symlink(root.join("target.rs"), &late).unwrap();
        assert_eq!(names(&mut intake), [root.join("target.rs"), late.clone()]);
    }

    #[test]
    fn looked_up_names_end_with_the_flush_window() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("source.rs");
        std::fs::write(&source, "").unwrap();
        let (mut filter, _rx) = filter(&root);
        assert!(filter.push_raw_paths(vec![source.clone()]));
        assert_eq!(filter.intake.window.names.len(), 1);
        assert!(filter.flush_pending());
        assert!(filter.intake.window.names.is_empty());

        // Without a batch there is no flush. The next event ends an old window.
        filter.intake.note_listed(root.clone());
        filter.intake.window.since = Instant::now().checked_sub(WATCHER_FLUSH_WINDOW);
        let folder = EventKind::Create(notify::event::CreateKind::Folder);
        filter.intake.note_event(&folder, true);
        assert!(filter.intake.was_listed(&root));
        filter.intake.note_event(&folder, false);
        assert!(!filter.intake.was_listed(&root));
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
            WatcherDispatchEvent::RescanRequired(RescanReason::RawInboxFull)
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

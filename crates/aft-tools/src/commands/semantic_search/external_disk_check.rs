//! Bounded text corpus for explicit patterns in an unpublished external repository.
//!
//! Published repositories are read through `ExternalSearch` and the index store.
//! Only the unpublished pattern fallback builds an ephemeral trigram corpus:
//! it walks with a deadline, reads source before docs under a second deadline,
//! and reports incomplete coverage when either budget runs out. It never reads
//! a saved legacy index or publishes anything to the target repository.

#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::external_exact::classify_file;
use crate::search_index::SearchIndex;

/// Time allowed for walking the project and comparing file metadata.
const WALK_BUDGET: Duration = Duration::from_secs(2);
/// Time allowed, after the walk, for reading changed and new files.
const REREAD_BUDGET: Duration = Duration::from_secs(1);

/// Separate budgets for walking the root and reading its files.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Budgets {
    pub walk: Duration,
    pub reread: Duration,
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static BUDGETS_FOR_TEST: Cell<Option<Budgets>> = const { Cell::new(None) };
}

/// The budgets, overridable per thread by tests.
fn budgets() -> Budgets {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(budgets) = BUDGETS_FOR_TEST.with(Cell::get) {
        return budgets;
    }
    Budgets {
        walk: WALK_BUDGET,
        reread: REREAD_BUDGET,
    }
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) fn with_budgets_for_test<R>(budgets: Budgets, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<Budgets>);
    impl Drop for Restore {
        fn drop(&mut self) {
            BUDGETS_FOR_TEST.with(|current| current.set(self.0));
        }
    }
    let _restore = Restore(BUDGETS_FOR_TEST.with(|current| current.replace(Some(budgets))));
    run()
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) const GENEROUS_BUDGETS: Budgets = Budgets {
    walk: Duration::from_secs(120),
    reread: Duration::from_secs(120),
};

#[cfg(test)]
fn collect_with_generous_budgets(root: &Path) -> CheckedIndex {
    with_budgets_for_test(GENEROUS_BUDGETS, || collect_bounded_corpus(root, |_| true))
}

/// Coverage of the bounded walk and reads used by one pattern request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DiskCheck {
    /// Files reached before the walk deadline.
    pub files_examined: usize,
    /// The latest walk reached every file under the root before its deadline.
    pub walk_complete: bool,
    /// Files admitted to the corpus or still awaiting a read.
    pub added: usize,
    /// Files whose current content the corpus holds.
    pub reread: usize,
    /// Walked files whose contents could not be resolved.
    pub not_reread: usize,
    pub time_limit_reached: bool,
}

impl DiskCheck {
    /// True when the walk finished and every reached file was resolved.
    pub(super) fn verified(&self) -> bool {
        self.walk_complete && self.not_reread == 0
    }

    pub(super) fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "complete": self.verified(),
            "files_examined": self.files_examined,
            "walk_complete": self.walk_complete,
            // Keep the public coverage shape; this corpus has no saved predecessor.
            "changed": 0,
            "content_unchanged": 0,
            "added": self.added,
            "removed": 0,
            "reread": self.reread,
            "not_reread": self.not_reread,
            "semantic_outdated": 0,
        })
    }
}

/// The ephemeral pattern index and the coverage of the reads that built it.
#[derive(Clone, Debug)]
pub(crate) struct CheckedIndex {
    /// Only the files the bounded walk read; never persisted.
    pub index: Arc<SearchIndex>,
    pub check: DiskCheck,
    /// Stable digest of the admitted paths and their observed stats, or `None`
    /// for an empty corpus; keeps ranking caches tied to the files read.
    pub applied_digest: Option<String>,
}

#[cfg(test)]
thread_local! {
    /// Maximum read attempts in one corpus build, standing in for the read
    /// deadline in tests that need a pass to stop at a known point.
    static WORK_LIMIT_FOR_TEST: Cell<Option<usize>> = const { Cell::new(None) };
}

fn work_limit() -> usize {
    #[cfg(test)]
    if let Some(limit) = WORK_LIMIT_FOR_TEST.with(Cell::get) {
        return limit;
    }
    usize::MAX
}

/// One file the walk reached.
struct WalkedFile {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    /// The index accounted for the file, including binary/size exclusions.
    resolved: bool,
}

/// Build the unpublished external pattern corpus with bounded, source-first reads.
/// Published repositories are served by `ExternalSearch` instead; this corpus
/// starts empty on every request and is never saved to the target repository.
pub(super) fn collect_bounded_corpus(
    root: &Path,
    can_read: impl Fn(&Path) -> bool,
) -> CheckedIndex {
    let budgets = budgets();
    let walk_deadline = Instant::now() + budgets.walk;
    let file_limit = crate::grep_executor::fallback_walk_limit();
    let mut check = DiskCheck::default();
    let coverage = crate::grep_executor::WalkCoverage::default();
    let mut walked = Vec::new();
    check.walk_complete = true;
    let walker = crate::search_index::checked_project_walk_builder(
        root,
        coverage.clone(),
        super::folder_scope::filters(),
    );
    for entry in walker.build() {
        check.time_limit_reached = Instant::now() >= walk_deadline;
        if check.time_limit_reached || crate::executor::current_job_cancelled() {
            check.walk_complete = false;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                coverage.record_error(root, error);
                continue;
            }
        };
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        if walked.len() == file_limit {
            check.walk_complete = false;
            break;
        }
        let metadata = match entry.metadata() {
            Ok(metadata) => metadata,
            Err(error) => {
                coverage.record_error(entry.path(), error);
                continue;
            }
        };
        walked.push(WalkedFile {
            path: entry.path().to_path_buf(),
            size: metadata.len(),
            modified: metadata.modified().unwrap_or(UNIX_EPOCH),
            resolved: false,
        });
    }
    check.walk_complete &= coverage.complete();
    check.files_examined = walked.len();
    let mut work: Vec<usize> = (0..walked.len()).collect();
    work.sort_by_cached_key(|&i| (classify_file(&walked[i].path), walked[i].path.clone()));
    let deadline = Instant::now() + budgets.reread;
    let mut index = SearchIndex::empty_ready_for_root(root);
    let mut remaining = work_limit();
    for &i in &work {
        let timed_out = Instant::now() >= deadline;
        check.time_limit_reached |= timed_out;
        if timed_out || crate::executor::current_job_cancelled() || remaining == 0 {
            break;
        }
        remaining -= 1;
        // A refused file stays unresolved and is counted in the existing
        // coverage report, without reading its contents into the corpus.
        if !can_read(&walked[i].path) {
            continue;
        }
        index.update_file(&walked[i].path);
        walked[i].resolved = index.path_to_id.contains_key(&walked[i].path);
    }
    let mut digest_entries = Vec::new();
    for file in &walked {
        if !file.resolved {
            check.not_reread += 1;
            check.added += 1;
        } else {
            check.added += 1;
            check.reread += 1;
            digest_entries.push((&file.path, file.size, file.modified));
        }
    }
    let applied_digest = (!digest_entries.is_empty()).then(|| {
        digest_entries.sort();
        let mut digest = blake3::Hasher::new();
        for (path, size, modified) in digest_entries {
            digest.update(b"+");
            digest.update(path.as_os_str().as_encoded_bytes());
            digest.update(&size.to_le_bytes());
            digest.update(
                &modified
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .to_le_bytes(),
            );
        }
        digest.finalize().to_hex()[..16].to_string()
    });
    CheckedIndex {
        index: Arc::new(index),
        check,
        applied_digest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().expect("project dir");
        let root = std::fs::canonicalize(dir.path()).expect("canonical root");
        for (relative, content) in files {
            let path = root.join(relative);
            std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
            std::fs::write(path, content).expect("write file");
        }
        (dir, root)
    }

    #[cfg(unix)]
    #[test]
    fn review_search_unpublished_corpus_discloses_unreadable_entries() {
        use std::os::unix::fs::PermissionsExt;

        let (_dir, root) = project(&[
            ("open.rs", "needle"),
            ("denied.rs", "needle"),
            ("closed/hidden.rs", "needle"),
        ]);
        let file = root.join("denied.rs");
        let closed = root.join("closed");
        let deny = || std::fs::Permissions::from_mode(0o000);
        std::fs::set_permissions(&file, deny()).unwrap();
        std::fs::set_permissions(&closed, deny()).unwrap();
        let denied = std::fs::File::open(&file).is_err() && std::fs::read_dir(&closed).is_err();
        let checked = denied.then(|| collect_with_generous_budgets(&root));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        std::fs::set_permissions(&closed, std::fs::Permissions::from_mode(0o700)).unwrap();
        let Some(checked) = checked else {
            eprintln!("permission fixture requires an unprivileged user");
            return;
        };
        assert!(!checked.check.verified());
        assert!(!checked.check.walk_complete);
        assert!(!checked.check.time_limit_reached);
        assert_eq!(checked.check.reread, 1);
        assert_eq!(checked.check.not_reread, 1);
    }

    #[test]
    fn review_search_unpublished_corpus_stops_at_the_fallback_file_limit() {
        let (_dir, root) = project(&[("a.rs", "needle"), ("b.rs", "needle"), ("c.rs", "needle")]);
        let run = |limit| {
            aft_engine::test_bridge::search_misc::grep_executor::with_walk_limit(limit, || {
                collect_with_generous_budgets(&root)
            })
        };
        let capped = run(2);
        assert_eq!(capped.check.files_examined, 2);
        assert_eq!(capped.check.reread, 2);
        assert!(!capped.check.walk_complete);
        assert!(!capped.check.verified());
        assert!(!capped.check.time_limit_reached);
        assert!(run(3).check.verified());
    }

    #[test]
    fn unpublished_pattern_corpus_is_bounded_and_source_first() {
        let (_dir, root) = project(&[
            ("a.md", "needle in docs\n"),
            ("src/z.rs", "pub fn needle() {}\n"),
        ]);
        WORK_LIMIT_FOR_TEST.with(|limit| limit.set(Some(1)));
        let checked = collect_with_generous_budgets(&root);
        WORK_LIMIT_FOR_TEST.with(|limit| limit.set(None));

        assert!(!checked.check.verified(), "{:?}", checked.check);
        assert_eq!(checked.check.files_examined, 2);
        assert_eq!(checked.check.added, 2);
        assert_eq!(checked.check.reread, 1);
        assert_eq!(checked.check.not_reread, 1);
        assert!(checked
            .index
            .path_to_id
            .contains_key(&root.join("src/z.rs")));
        assert!(!checked.index.path_to_id.contains_key(&root.join("a.md")));
    }

    #[test]
    fn unpublished_pattern_corpus_reports_complete_coverage() {
        let (_dir, root) = project(&[("src/lib.rs", "pub fn kept_needle() {}\n")]);
        let checked = collect_with_generous_budgets(&root);
        assert!(checked.check.verified(), "{:?}", checked.check);
        assert_eq!(checked.check.files_examined, 1);
        assert_eq!(checked.check.added, 1);
        assert_eq!(checked.check.reread, 1);
        assert!(checked.applied_digest.is_some());
        let data = checked.check.to_json();
        for key in [
            "changed",
            "content_unchanged",
            "removed",
            "semantic_outdated",
        ] {
            assert_eq!(data[key], 0, "{data}");
        }
    }

    #[test]
    fn unpublished_pattern_corpus_reports_expired_read_budget() {
        let (_dir, root) = project(&[("a.rs", "needle")]);
        let checked = with_budgets_for_test(
            Budgets {
                reread: Duration::ZERO,
                ..GENEROUS_BUDGETS
            },
            || collect_bounded_corpus(&root, |_| panic!("the read deadline already expired")),
        );
        assert!(checked.check.walk_complete);
        assert!(checked.check.time_limit_reached);
        assert!(!checked.check.verified());
        assert_eq!(checked.check.files_examined, 1);
        assert_eq!(checked.check.reread, 0);
        assert_eq!(checked.check.not_reread, 1);
    }
}

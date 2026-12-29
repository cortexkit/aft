//! Bounded text corpus for explicit patterns in an unpublished external repository.
//!
//! Published repositories are read through `ExternalSearch` and the index store.
//! Only the unpublished pattern fallback builds an ephemeral trigram corpus. It
//! walks with a deadline, then spends a second budget on two steps: a parallel
//! scan runs the pattern over every walked file, and what is left of the budget
//! indexes files for ranking the query.
//! Incomplete coverage of either step is reported. It never reads a saved
//! legacy index or publishes anything to the target repository.

#[cfg(any(test, feature = "test-support"))]
use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::external_exact::classify_file;
use super::regex_route;
use crate::pattern_compile::CompiledPattern;
use crate::search_index::{
    collect_grep_matches_in_files, GrepExaminationLimits, GrepFileCollection, SearchIndex,
};

/// Time allowed for walking the project and comparing file metadata.
const WALK_BUDGET: Duration = Duration::from_secs(2);
/// Time allowed, after the walk, for scanning the files and indexing them.
const REREAD_BUDGET: Duration = Duration::from_secs(1);

/// How much of the read budget the pattern scan may use. A project too large
/// to scan in that time still leaves some of the budget to rank the query.
fn scan_budget(reread: Duration) -> Duration {
    reread / 4 * 3
}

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
    with_budgets_for_test(GENEROUS_BUDGETS, || {
        collect_bounded_corpus(root, &pattern("needle"), false, true, |_, _| true)
    })
}

#[cfg(test)]
fn pattern(text: &str) -> CompiledPattern {
    use crate::pattern_compile::{compile, CompileOpts, CompileResult};
    match compile(text, CompileOpts::default()) {
        CompileResult::Ok(compiled) => compiled,
        _ => panic!("{text} is a valid pattern"),
    }
}

/// Coverage of the bounded walk, scan and index used by one pattern request.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DiskCheck {
    /// Files reached before the walk deadline, not counting `tests_left_out`.
    pub files_examined: usize,
    /// Test files skipped because the request did not ask for them.
    pub tests_left_out: usize,
    /// The latest walk reached every file under the root before its deadline.
    pub walk_complete: bool,
    /// Files the pattern was checked against.
    pub scanned: usize,
    /// Of `files_examined`, how many the query is ranked over; `None` when the
    /// request has no query.
    pub ranked: Option<usize>,
    /// The walk or the scan ran out of time.
    pub time_limit_reached: bool,
    /// Indexing files for the query ran out of time.
    pub ranking_time_limit_reached: bool,
}

impl DiskCheck {
    /// Walked files the pattern was not checked against: the time ran out, or
    /// they could not be read.
    pub(super) fn not_scanned(&self) -> usize {
        self.files_examined.saturating_sub(self.scanned)
    }

    /// True when the walk finished and the pattern was checked against every
    /// file it reached.
    pub(super) fn verified(&self) -> bool {
        self.walk_complete && self.not_scanned() == 0
    }

    /// The number of files the query was ranked over, when that is not all.
    pub(super) fn partly_ranked(&self) -> Option<usize> {
        self.ranked.filter(|ranked| *ranked < self.files_examined)
    }

    pub(super) fn to_json(&self) -> serde_json::Value {
        let mut data = serde_json::json!({
            "complete": self.verified() && self.partly_ranked().is_none(),
            "pattern_complete": self.verified(),
            "files_examined": self.files_examined,
            "walk_complete": self.walk_complete,
            // Keep the public coverage shape; this corpus has no saved predecessor.
            "changed": 0,
            "content_unchanged": 0,
            "added": self.files_examined,
            "removed": 0,
            "reread": self.scanned,
            "not_reread": self.not_scanned(),
            "semantic_outdated": 0,
        });
        if let Some(ranked) = self.ranked {
            data["query_files_ranked"] = serde_json::json!(ranked);
        }
        data
    }
}

/// The pattern's matches, the ephemeral index the query is ranked over, and
/// the coverage of the reads behind both.
#[derive(Clone, Debug)]
pub(crate) struct CheckedIndex {
    pub matches: GrepFileCollection,
    /// Only the files there was time to index; never persisted.
    pub index: Arc<SearchIndex>,
    pub check: DiskCheck,
    /// Stable digest of the walked paths, their observed stats and which of
    /// them were scanned and indexed, or `None` when nothing was read; keeps
    /// ranking caches tied to the files read.
    pub applied_digest: Option<String>,
}

#[cfg(test)]
thread_local! {
    /// Most files one corpus build indexes, standing in for the read
    /// deadline in tests that need a pass to stop at a known point.
    pub(super) static WORK_LIMIT_FOR_TEST: Cell<Option<usize>> = const { Cell::new(None) };
}

fn work_limit() -> usize {
    #[cfg(test)]
    if let Some(limit) = WORK_LIMIT_FOR_TEST.with(Cell::get) {
        return limit;
    }
    usize::MAX
}

/// One file admitted by the requested scope.
struct WalkedFile {
    path: PathBuf,
    size: u64,
    modified: SystemTime,
    /// No other name links to the file, so its path alone says what it is.
    single_name: bool,
    /// A test file the request did not ask for: never shown or scanned.
    left_out: bool,
}

fn collect_candidates(
    root: &Path,
    include_tests: bool,
    walk_budget: Duration,
    check: &mut DiskCheck,
) -> Vec<WalkedFile> {
    // An explicitly named file is the whole corpus, even if a directory
    // search would skip it. Keep the read-policy check before scanning it.
    if let Some(file) = super::folder_scope::file() {
        let Ok(metadata) = crate::bounded_io::metadata(&file) else {
            return Vec::new();
        };
        if !metadata.is_file() {
            return Vec::new();
        }
        check.walk_complete = true;
        // Spell the file as a walk from `root` would. On Windows it can carry
        // the `\\?\` prefix that the root and the index don't have.
        let path = crate::path_identity::normalize_path(&file)
            .strip_prefix(crate::path_identity::normalize_path(root))
            .ok()
            .filter(|relative| !relative.as_os_str().is_empty())
            .map_or_else(|| file.to_path_buf(), |relative| root.join(relative));
        return vec![WalkedFile {
            path,
            size: metadata.len(),
            modified: metadata.modified().unwrap_or(UNIX_EPOCH),
            // Check access without relying on the path alone: the file may have other links.
            single_name: false,
            left_out: false,
        }];
    }

    let walk_deadline = Instant::now() + walk_budget;
    let file_limit = crate::grep_executor::fallback_walk_limit();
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
        let found = aft_base::file_identity::symlink_metadata_with_link_count(entry.path());
        let (metadata, links) = match found {
            Ok(found) => found,
            Err(error) => {
                coverage.record_error(entry.path(), error);
                continue;
            }
        };
        walked.push(WalkedFile {
            path: entry.path().to_path_buf(),
            size: metadata.len(),
            modified: metadata.modified().unwrap_or(UNIX_EPOCH),
            single_name: links == 1,
            left_out: !super::path_allowed_by_include_tests(entry.path(), root, include_tests),
        });
    }
    check.walk_complete &= coverage.complete();
    walked
}

/// Search an unpublished external project for `pattern` and, when `rank_query`
/// asks for it, index files for ranking the query. Both steps are bounded and
/// prioritize source files. Published repositories are served by `ExternalSearch`
/// instead; this corpus starts empty on every request and is never saved to
/// the target repository.
///
/// `can_read` gets each file's path and whether that is the file's only name.
/// It runs for every file, so it must not repeat work per file: a check that
/// took the time of a full path validation would use up the whole budget.
pub(super) fn collect_bounded_corpus(
    root: &Path,
    pattern: &CompiledPattern,
    include_tests: bool,
    rank_query: bool,
    can_read: impl Fn(&Path, bool) -> bool,
) -> CheckedIndex {
    let budgets = budgets();
    let mut check = DiskCheck::default();
    let mut walked = collect_candidates(root, include_tests, budgets.walk, &mut check);
    check.tests_left_out = walked.iter().filter(|file| file.left_out).count();
    check.files_examined = walked.len() - check.tests_left_out;
    walked.sort_by_cached_key(|file| (classify_file(&file.path), file.path.clone()));

    let read_started = Instant::now();
    let scan_deadline = read_started + scan_budget(budgets.reread);
    // The request's access rules can only be asked on this thread. A refused
    // file is never read, and counts as not scanned.
    let mut scanned = Vec::with_capacity(check.files_examined);
    for file in walked.iter().filter(|file| !file.left_out) {
        let timed_out = Instant::now() >= scan_deadline;
        check.time_limit_reached |= timed_out;
        if timed_out || crate::executor::current_job_cancelled() {
            break;
        }
        if can_read(&file.path, file.single_name) {
            scanned.push((file.path.as_path(), file.modified));
        }
    }
    let limits = GrepExaminationLimits {
        budget: scan_deadline.saturating_duration_since(Instant::now()),
        ..regex_route::limits()
    };
    let mut matches = super::waits::timed(super::waits::SearchWait::Rayon, || {
        let keep = &regex_route::keep_past_line_limit;
        collect_grep_matches_in_files(pattern, &scanned, limits, keep)
    });
    check.time_limit_reached |=
        matches.examination_capped && !crate::executor::current_job_cancelled();
    check.scanned = matches.files_verified;
    matches.candidate_files = check.files_examined;
    // Even a finished scan of the files it was given cannot claim that the
    // pattern matched nothing if the walk or the reads left files unchecked.
    matches.examination_capped |= !check.verified();

    let mut index = SearchIndex::empty_ready_for_root(root);
    if rank_query {
        let deadline = read_started + budgets.reread;
        let mut remaining = work_limit();
        // Which files are indexed decides how rare each word of the query
        // looks, and so the ranking. The order is source first over every
        // file, unshown tests included. In the search benchmark, replayed
        // against a project without an index, starting with the files the
        // pattern matched or leaving the tests out did not rank better.
        for file in &walked {
            check.ranking_time_limit_reached = Instant::now() >= deadline;
            if check.ranking_time_limit_reached
                || crate::executor::current_job_cancelled()
                || remaining == 0
            {
                break;
            }
            remaining -= 1;
            if can_read(&file.path, file.single_name) {
                index.update_file(&file.path);
            }
        }
        let shown =
            |file: &&WalkedFile| !file.left_out && index.path_to_id.contains_key(&file.path);
        check.ranked = Some(walked.iter().filter(shown).count());
    }
    let applied_digest = (check.scanned > 0 || !index.path_to_id.is_empty()).then(|| {
        let mut digest = blake3::Hasher::new();
        digest.update(&check.scanned.to_le_bytes());
        for file in &walked {
            let indexed = index.path_to_id.contains_key(&file.path);
            digest.update(if indexed { b"+" } else { b"-" });
            digest.update(file.path.as_os_str().as_encoded_bytes());
            digest.update(&file.size.to_le_bytes());
            digest.update(
                &file
                    .modified
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
                    .to_le_bytes(),
            );
        }
        digest.finalize().to_hex()[..16].to_string()
    });
    CheckedIndex {
        matches,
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
        assert_eq!(checked.check.scanned, 1);
        assert_eq!(checked.check.not_scanned(), 1);
        assert!(checked.matches.examination_capped);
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
        assert_eq!(capped.check.scanned, 2);
        assert!(!capped.check.walk_complete);
        assert!(!capped.check.verified());
        assert!(!capped.check.time_limit_reached);
        assert!(run(3).check.verified());
    }

    /// The scan checks the pattern in every file whatever there is time to
    /// index, and files are indexed source first, matched or not.
    #[test]
    fn unpublished_pattern_corpus_scans_all_files_and_indexes_source_first() {
        let (_dir, root) = project(&[
            ("a.md", "needle in docs\n"),
            ("logo.png", "\u{0}needle"),
            ("src/b.rs", "pub fn unrelated() {}\n"),
            ("src/z.rs", "pub fn needle() {}\n"),
        ]);
        let run = |limit| {
            WORK_LIMIT_FOR_TEST.with(|work| work.set(Some(limit)));
            let checked = collect_with_generous_budgets(&root);
            WORK_LIMIT_FOR_TEST.with(|work| work.set(None));
            checked
        };
        let checked = run(2);
        assert_eq!(checked.check.files_examined, 4);
        assert!(checked.check.verified(), "{:?}", checked.check);
        assert!(!checked.matches.examination_capped);
        assert_eq!(checked.check.partly_ranked(), Some(2));
        assert_eq!(checked.check.to_json()["pattern_complete"], true);
        assert_eq!(checked.check.to_json()["complete"], false);
        let mut matched = checked
            .matches
            .files
            .iter()
            .map(|file| file.path.clone())
            .collect::<Vec<_>>();
        matched.sort();
        assert_eq!(matched, [root.join("a.md"), root.join("src/z.rs")]);
        let indexed = |file: &str| checked.index.path_to_id.contains_key(&root.join(file));
        assert!(indexed("src/b.rs") && indexed("src/z.rs"));
        assert!(!indexed("a.md"));
        assert_ne!(run(1).applied_digest, checked.applied_digest);
    }

    /// A match or a ranked name would show what is in a file that the session
    /// may not read.
    #[test]
    fn unpublished_pattern_corpus_neither_scans_nor_indexes_a_refused_file() {
        let (_dir, root) = project(&[
            ("src/open.rs", "pub fn needle() {}\n"),
            ("src/private.rs", "pub fn needle() {}\n"),
        ]);
        let private = root.join("src/private.rs");
        let checked = with_budgets_for_test(GENEROUS_BUDGETS, || {
            collect_bounded_corpus(&root, &pattern("needle"), false, true, |path, _| {
                path != private
            })
        });
        let matched = checked.matches.files.iter().map(|file| &file.path);
        assert_eq!(matched.collect::<Vec<_>>(), [&root.join("src/open.rs")]);
        assert!(!checked.index.path_to_id.contains_key(&private));
        assert_eq!(checked.check.not_scanned(), 1);
        assert!(!checked.check.verified(), "the reply must name the gap");
    }

    #[test]
    fn unpublished_pattern_corpus_leaves_out_test_files_unless_asked() {
        let (_dir, root) = project(&[
            ("src/lib.rs", "pub fn needle() {}\n"),
            ("tests/lib_test.rs", "fn uses() { needle(); }\n"),
        ]);
        let run = |include_tests| {
            with_budgets_for_test(GENEROUS_BUDGETS, || {
                collect_bounded_corpus(&root, &pattern("needle"), include_tests, true, |_, _| true)
            })
        };
        let without = run(false);
        assert!(without.check.verified());
        assert_eq!(without.check.files_examined, 1);
        assert_eq!(without.check.tests_left_out, 1);
        assert_eq!(without.matches.files.len(), 1);
        assert_eq!(without.check.ranked, Some(1));
        assert_eq!(without.check.partly_ranked(), None);
        assert_eq!(without.index.path_to_id.len(), 2, "tests still count words");
        let with = run(true);
        assert_eq!(with.check.files_examined, 2);
        assert_eq!(with.check.tests_left_out, 0);
        assert_eq!(with.matches.files.len(), 2);
    }

    #[test]
    fn unpublished_pattern_corpus_without_a_query_indexes_nothing() {
        let (_dir, root) = project(&[("src/lib.rs", "pub fn needle() {}\n")]);
        let checked = with_budgets_for_test(GENEROUS_BUDGETS, || {
            collect_bounded_corpus(&root, &pattern("needle"), false, false, |_, _| true)
        });
        assert_eq!(checked.matches.files.len(), 1);
        assert!(checked.check.verified());
        assert_eq!(checked.check.ranked, None);
        assert!(checked.index.path_to_id.is_empty());
        assert!(checked.applied_digest.is_some());
    }

    #[test]
    fn unpublished_pattern_corpus_reports_complete_coverage() {
        let (_dir, root) = project(&[("src/lib.rs", "pub fn kept_needle() {}\n")]);
        let checked = collect_with_generous_budgets(&root);
        assert!(checked.check.verified(), "{:?}", checked.check);
        assert_eq!(checked.check.files_examined, 1);
        assert_eq!(checked.check.scanned, 1);
        assert_eq!(checked.check.ranked, Some(1));
        assert!(checked.applied_digest.is_some());
        let data = checked.check.to_json();
        assert_eq!(data["complete"], true, "{data}");
        assert_eq!(data["pattern_complete"], true, "{data}");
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
            || {
                collect_bounded_corpus(&root, &pattern("needle"), false, true, |_, _| {
                    panic!("the read deadline already expired")
                })
            },
        );
        assert!(checked.check.walk_complete);
        assert!(checked.check.time_limit_reached);
        assert!(!checked.check.verified());
        assert_eq!(checked.check.files_examined, 1);
        assert_eq!(checked.check.scanned, 0);
        assert_eq!(checked.check.not_scanned(), 1);
    }
}

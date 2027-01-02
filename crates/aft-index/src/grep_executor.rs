use std::collections::{HashMap, HashSet};
use std::env;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Text note for a grep or glob whose search path holds no searchable file.
pub(crate) const NO_FILES_IN_SCOPE_NOTE: &str =
    "(No files were found after default directory skips (.git, node_modules, target, etc.); nothing was searched.)";

#[cfg(test)]
use ignore::WalkBuilder;
use rayon::prelude::*;

pub mod documents;
#[doc(hidden)]
pub mod git_exclude;
pub(crate) mod merge;
pub mod multi_path;
mod walk_coverage;

#[doc(hidden)]
pub use walk_coverage::{plural, preserve_walk_at_read_deadline, walk_coverage_note};

use self::multi_path::{dedupe_nested_paths, resolve_path_or_multi, SearchPathResolution};
#[cfg(test)]
use self::{
    merge::{merge_grep_results, merge_grep_results_with_canonicalizer},
    multi_path::canonical_key,
};
use crate::data_layer::host::{IndexHost, TextView};
use crate::data_layer::text_scope::CandidatePlan;
use crate::large_read::{MatchVisit, ScanLines};
use crate::pattern_compile::CompiledPattern;
use crate::protocol::Response;
use crate::read_policy::ReadPolicy;
use crate::search_index::{
    build_path_filters, decompose_grep_pattern, resolve_search_scope,
    sort_grep_matches_by_mtime_desc, sort_walked_paths_by_mtime_desc, GrepMatch, GrepPathExclusion,
    GrepQueryPhaseTimings, GrepResult, GrepScanDeadline, GrepScanOrder, IndexStatus, PathFilters,
    RegexQuery, WalkBound,
};

/// Maximum files enumerated during filesystem search fallback walks.
pub(crate) const MAX_FALLBACK_WALK_FILES: usize = 50_000;

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static WALK_LIMIT: std::cell::Cell<usize> = const { std::cell::Cell::new(MAX_FALLBACK_WALK_FILES) };
    static WALK_BUDGET: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::from_secs(10)) };
    static WALK_ENTRY_DELAY: std::cell::Cell<Duration> = const { std::cell::Cell::new(Duration::ZERO) };
    static WALK_DEADLINE_AFTER_MATCHES: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    #[cfg(test)]
    static WALK_DEADLINE_AT_SORT: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// Fallback filesystem walks started on this thread, by grep's bounded
    /// walk or by aft_search's degraded lexical scan. Tests read it to prove
    /// a request answered without walking the project, which a reply's
    /// wall-clock time cannot show on a loaded machine.
    static FALLBACK_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    #[cfg(test)]
    static TARGET_WALK_BUILDERS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static IGNORE_PROBE_STATE: std::cell::Cell<Option<IgnoreProbeStateForTest>> = const { std::cell::Cell::new(None) };
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone, Copy)]
pub enum IgnoreProbeStateForTest {
    Ready,
    Pending,
    Busy,
}

/// Pin completion on the calling thread without changing process-wide state
/// or racing the optional worker. Evidence still comes from the real folder.
#[cfg(any(test, feature = "test-support"))]
pub fn with_ignore_probe_state_for_test<R>(
    state: IgnoreProbeStateForTest,
    run: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<IgnoreProbeStateForTest>);
    impl Drop for Restore {
        fn drop(&mut self) {
            IGNORE_PROBE_STATE.with(|current| current.set(self.0));
        }
    }
    let _restore = Restore(IGNORE_PROBE_STATE.with(|current| current.replace(Some(state))));
    run()
}

/// Records that a fallback filesystem walk started on this thread.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn note_fallback_walk_for_test() {
    FALLBACK_WALKS.with(|walks| walks.set(walks.get() + 1));
}

#[doc(hidden)]
pub fn fallback_walk_limit() -> usize {
    #[cfg(any(test, feature = "test-support"))]
    {
        WALK_LIMIT.with(|limit| limit.get())
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        MAX_FALLBACK_WALK_FILES
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn with_walk_limit<R>(limit: usize, run: impl FnOnce() -> R) -> R {
    struct Restore(usize);
    impl Drop for Restore {
        fn drop(&mut self) {
            WALK_LIMIT.with(|limit| limit.set(self.0));
        }
    }
    let _restore = Restore(WALK_LIMIT.with(|current| current.replace(limit)));
    run()
}
#[doc(hidden)]
pub use crate::bounded_io::FALLBACK_WALK_BUDGET;
const FALLBACK_WALK_RETURN_MARGIN: Duration = Duration::from_millis(100);

#[doc(hidden)]
pub fn fallback_walk_budget() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    {
        return WALK_BUDGET.with(std::cell::Cell::get);
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        FALLBACK_WALK_BUDGET
    }
}

fn fallback_walk_entry_delay() -> Duration {
    #[cfg(any(test, feature = "test-support"))]
    {
        return WALK_ENTRY_DELAY.with(std::cell::Cell::get);
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        Duration::ZERO
    }
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn with_fallback_walk_budget_for_test<R>(budget: Duration, run: impl FnOnce() -> R) -> R {
    struct Restore(Duration);
    impl Drop for Restore {
        fn drop(&mut self) {
            WALK_BUDGET.with(|current| current.set(self.0));
        }
    }
    let _restore = Restore(WALK_BUDGET.with(|current| current.replace(budget)));
    run()
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn with_fallback_walk_entry_delay_for_test<R>(delay: Duration, run: impl FnOnce() -> R) -> R {
    struct Restore(Duration);
    impl Drop for Restore {
        fn drop(&mut self) {
            WALK_ENTRY_DELAY.with(|current| current.set(self.0));
        }
    }
    let _restore = Restore(WALK_ENTRY_DELAY.with(|current| current.replace(delay)));
    run()
}

/// Make the bounded fallback walk behave as if its time budget ran out right
/// after it published `matches` matching paths. The walk budget's clock starts
/// before the walk thread is scheduled and its walker is built, so a short
/// budget can expire before the first entry on a slow runner; counting matches
/// instead makes a time-limit test independent of runner speed.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn with_fallback_walk_deadline_after_matches_for_test<R>(
    matches: usize,
    run: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<usize>);
    impl Drop for Restore {
        fn drop(&mut self) {
            WALK_DEADLINE_AFTER_MATCHES.with(|current| current.set(self.0));
        }
    }
    let _restore =
        Restore(WALK_DEADLINE_AFTER_MATCHES.with(|current| current.replace(Some(matches))));
    run()
}

/// Post-walk sorts run by walks that had already reached their time limit.
/// The sort reads each path's metadata, which a timed-out walk has no time
/// for, so this stays zero unless the guard that skips it is broken. It is
/// process-wide because the walk runs on a helper thread.
#[cfg(any(test, feature = "test-support"))]
static TIMED_OUT_WALK_SORTS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub fn timed_out_walk_sorts_for_test() -> usize {
    TIMED_OUT_WALK_SORTS.load(std::sync::atomic::Ordering::SeqCst)
}

#[derive(Clone, Debug)]
pub struct FallbackWalkOutcome {
    /// The first traversal error, retained so an empty walk cannot prove absence.
    pub error: Option<String>,
    pub files: Vec<PathBuf>,
    pub walk_truncated: bool,
    /// True only when the iterator stopped because its walk deadline expired.
    pub walk_time_limit_reached: bool,
    pub walk_entry_limit_reached: bool,
    /// Foreign filesystem mounts skipped before a recursive fallback could open them.
    pub skipped_foreign_mounts: usize,
    pub entries_visited: usize,
}

#[derive(Clone)]
struct WalkLog {
    reason: &'static str,
    root: PathBuf,
    tool: &'static str,
    entries: usize,
    files: usize,
    elapsed_ms: u128,
    entry_limit: bool,
    time_limit: bool,
    count: usize,
}

impl WalkLog {
    fn emit(&self) {
        crate::slog_info!(
            "fallback walk: reason={} root={:?} tool={} entries_visited={} files_kept={} elapsed_ms={} entry_limit={} time_budget={} count={}",
            self.reason, self.root, self.tool, self.entries, self.files, self.elapsed_ms,
            self.entry_limit, self.time_limit, self.count
        );
    }
}

// Emit the first walk immediately; sum subsequent walks for the same reason
// and root over the next minute. A waiting worker flushes even if traffic stops.
// Counts, entries, files and elapsed milliseconds in a summary are totals.
type WalkLogMap = HashMap<(&'static str, PathBuf), (Instant, Option<WalkLog>)>;

fn log_fallback_walk(log: WalkLog) {
    if !crate::logging::slog_info_enabled(module_path!()) {
        return;
    }
    static COALESCER: OnceLock<Option<Arc<(Mutex<WalkLogMap>, Condvar)>>> = OnceLock::new();
    let coalescer = COALESCER.get_or_init(|| {
        let shared = Arc::new((Mutex::new(WalkLogMap::new()), Condvar::new()));
        let worker = Arc::clone(&shared);
        let spawned = std::thread::Builder::new()
            .name("aft-walk-log".into())
            .spawn(move || {
                let (lock, wake) = &*worker;
                let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    let now = Instant::now();
                    let mut expired = Vec::new();
                    pending.retain(|_, (deadline, summary)| {
                        if *deadline <= now {
                            if let Some(summary) = summary.take() {
                                expired.push(summary);
                            }
                            false
                        } else {
                            true
                        }
                    });
                    if !expired.is_empty() {
                        drop(pending);
                        for summary in expired {
                            summary.emit();
                        }
                        pending = lock.lock().unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    if let Some(deadline) = pending.values().map(|(deadline, _)| *deadline).min() {
                        pending = wake
                            .wait_timeout(pending, deadline.saturating_duration_since(now))
                            .unwrap_or_else(|e| e.into_inner())
                            .0;
                    } else {
                        pending = wake.wait(pending).unwrap_or_else(|e| e.into_inner());
                    }
                }
            });
        spawned.ok().map(|_| shared)
    });
    let Some(coalescer) = coalescer else {
        log.emit();
        return;
    };
    let (lock, wake) = &**coalescer;
    let mut pending = lock.lock().unwrap_or_else(|e| e.into_inner());
    let key = (log.reason, log.root.clone());
    if let Some((_, summary)) = pending.get_mut(&key) {
        if let Some(summary) = summary {
            summary.count += 1;
            summary.entries += log.entries;
            summary.files += log.files;
            summary.elapsed_ms += log.elapsed_ms;
            summary.entry_limit |= log.entry_limit;
            summary.time_limit |= log.time_limit;
            if summary.tool != log.tool {
                summary.tool = "mixed";
            }
        } else {
            *summary = Some(log);
        }
    } else {
        log.emit();
        pending.insert(key, (Instant::now() + Duration::from_secs(60), None));
        wake.notify_one();
    }
}

/// Counts describe what a walk actually visited. The empty-scope explanation
/// uses a separate walk that counts ignored directories once, not their contents.
#[derive(Clone, Copy, Debug, Default)]
#[doc(hidden)]
pub struct ScopeFileCounts {
    pub examined: usize,
    pub ignored: usize,
    pub filtered: usize,
    pub eligible: usize,
    pub entries_visited: usize,
}

pub(crate) const MAX_IGNORE_PROBE_ENTRIES: usize = 4096;
const MAX_SCOPE_DIAGNOSTIC_ENTRIES: usize = 20_000;
pub(crate) use crate::list_surfaces::grep::MAX_IGNORED_SCOPE_NAMES;

#[derive(Debug, Default)]
#[doc(hidden)]
pub struct IgnoredScopeEntries {
    pub names: Vec<String>,
    pub total: usize,
    pub truncated: bool,
}

const IGNORE_PROBE_JOIN_BUDGET: Duration = Duration::from_millis(1);

#[derive(Debug)]
#[doc(hidden)]
pub struct IgnoredScopeProbe {
    result: std::sync::mpsc::Receiver<Option<IgnoredScopeEntries>>,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
    deadline: Instant,
    #[cfg(any(test, feature = "test-hooks", feature = "test-support"))]
    _pending: Option<std::sync::mpsc::SyncSender<Option<IgnoredScopeEntries>>>,
}

impl IgnoredScopeProbe {
    #[doc(hidden)]
    pub fn finish(self) -> Option<IgnoredScopeEntries> {
        let wait =
            IGNORE_PROBE_JOIN_BUDGET.min(self.deadline.saturating_duration_since(Instant::now()));
        self.result.recv_timeout(wait).ok().flatten()
    }

    #[cfg(any(test, feature = "test-hooks", feature = "test-support"))]
    fn ready(result: Option<IgnoredScopeEntries>, deadline: Instant) -> Self {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let _ = sender.send(result);
        Self {
            result: receiver,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            deadline,
            _pending: None,
        }
    }

    #[cfg(any(test, feature = "test-hooks", feature = "test-support"))]
    fn pending(deadline: Instant) -> Self {
        let (sender, result) = std::sync::mpsc::sync_channel(1);
        Self {
            result,
            cancelled: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            deadline,
            _pending: Some(sender),
        }
    }
}

impl Drop for IgnoredScopeProbe {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
    }
}

type IgnoreProbeJob = Box<dyn FnOnce() + Send>;

struct IgnoreProbeWorker {
    sender: std::sync::mpsc::SyncSender<IgnoreProbeJob>,
    busy: Arc<std::sync::atomic::AtomicBool>,
}

struct IgnoreProbeBusy(Arc<std::sync::atomic::AtomicBool>);

impl Drop for IgnoreProbeBusy {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl IgnoreProbeWorker {
    fn new() -> Option<Self> {
        let (sender, receiver) = std::sync::mpsc::sync_channel::<IgnoreProbeJob>(1);
        std::thread::Builder::new()
            .name("aft-grep-ignore-probe".into())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
                }
            })
            .ok()?;
        Some(Self {
            sender,
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        })
    }

    fn start(
        &self,
        deadline: Instant,
        work: impl FnOnce(Arc<std::sync::atomic::AtomicBool>) -> Option<IgnoredScopeEntries>
            + Send
            + 'static,
    ) -> Option<IgnoredScopeProbe> {
        if self
            .busy
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return None;
        }
        let busy = IgnoreProbeBusy(Arc::clone(&self.busy));
        let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop = Arc::clone(&cancelled);
        let (sender, result) = std::sync::mpsc::sync_channel(1);
        self.sender
            .try_send(Box::new(move || {
                let _busy = busy;
                if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
                    return;
                }
                let answer = work(Arc::clone(&stop));
                if !stop.load(Ordering::Acquire) {
                    let _ = sender.send(answer);
                }
            }))
            .ok()?;
        Some(IgnoredScopeProbe {
            result,
            cancelled,
            deadline,
            #[cfg(any(test, feature = "test-hooks", feature = "test-support"))]
            _pending: None,
        })
    }
}

/// Ignore coverage is optional: it never queues behind another probe or uses
/// search's Rayon workers. A late answer is discarded after a one-ms join.
#[doc(hidden)]
pub fn start_scope_ignored_probe(scope: &GrepScope) -> Option<IgnoredScopeProbe> {
    let [root] = scope.roots.as_slice() else {
        return None;
    };
    if aft_db::read_fence::active() || root.ignored_target {
        return None;
    }
    let deadline = crate::bounded_io::deadline_before_io_timeout(
        &root.search_root,
        fallback_walk_budget(),
        FALLBACK_WALK_RETURN_MARGIN,
    );
    if Instant::now() >= deadline {
        return None;
    }
    #[cfg(any(test, feature = "test-support"))]
    if let Some(state) = IGNORE_PROBE_STATE.with(std::cell::Cell::get) {
        return match state {
            IgnoreProbeStateForTest::Ready => Some(IgnoredScopeProbe::ready(
                scope_ignored_entries(scope),
                deadline,
            )),
            IgnoreProbeStateForTest::Pending => Some(IgnoredScopeProbe::pending(deadline)),
            IgnoreProbeStateForTest::Busy => None,
        };
    }
    #[cfg(feature = "test-hooks")]
    match std::env::var("AFT_TEST_GREP_IGNORE_PROBE").as_deref() {
        Ok("ready") => {
            return Some(IgnoredScopeProbe::ready(
                scope_ignored_entries(scope),
                deadline,
            ));
        }
        Ok("pending") => return Some(IgnoredScopeProbe::pending(deadline)),
        Ok("busy") => return None,
        _ => {}
    }
    static WORKER: std::sync::OnceLock<Option<IgnoreProbeWorker>> = std::sync::OnceLock::new();
    let worker = WORKER.get_or_init(IgnoreProbeWorker::new).as_ref()?;
    let scope = scope.clone();
    let fence = aft_db::read_fence::capture().without_floor_disclosure();
    let alloc_label = crate::alloc_trace::carry();
    let cancellation = crate::executor::current_job_cancellation();
    // Do not retain the request's mutable failure/skip collectors in work that
    // may outlive its reply. The independent budget still ends with the request.
    let budget = crate::bounded_io::with_budget(None, || {
        crate::bounded_io::Budget::after(deadline.saturating_duration_since(Instant::now()))
            .capped(deadline)
    });
    worker.start(deadline, move |cancelled| {
        let _alloc_label = alloc_label.enter();
        let _cancellation = cancellation.map(crate::executor::install_job_cancellation);
        aft_db::read_fence::inherit(fence, || {
            crate::bounded_io::with_budget(Some(budget), || {
                scope_ignored_entries_cancellable(&scope, cancelled)
            })
        })
    })
}

impl ScopeFileCounts {
    #[doc(hidden)]
    pub fn add(&mut self, other: Self) {
        self.examined += other.examined;
        self.ignored += other.ignored;
        self.filtered += other.filtered;
        self.eligible += other.eligible;
        self.entries_visited += other.entries_visited;
    }

    #[doc(hidden)]
    pub fn empty_note(&self, include_only: bool) -> String {
        self.empty_note_with_hint(include_only, "pass the file path directly to search them")
    }

    #[doc(hidden)]
    pub fn empty_glob_note(&self) -> String {
        self.empty_note_with_hint(true, "name the ignored folder in the pattern to search it")
    }

    fn empty_note_with_hint(&self, include_only: bool, hint: &str) -> String {
        let mut reasons = Vec::new();
        if self.ignored > 0 {
            reasons.push(format!(
                "{} ignored items (directories counted once) excluded by ignore rules or default skips (.gitignore / info/exclude / .ignore / .aftignore); {hint}",
                self.ignored
            ));
        }
        if self.filtered > 0 {
            reasons.push(if include_only {
                format!(
                    "the include pattern matched none of {} files",
                    self.filtered
                )
            } else {
                format!("include/exclude patterns excluded {} files", self.filtered)
            });
        }
        if reasons.is_empty() {
            if self.examined == 0 {
                return NO_FILES_IN_SCOPE_NOTE.to_string();
            }
            reasons.push(format!(
                "{} files were examined but none were searched",
                self.examined
            ));
        }
        format!(
            "(0 files searched: {}; nothing was searched.)",
            reasons.join("; ")
        )
    }
}

#[derive(Clone, Debug, Default)]
struct FallbackWalkProgress {
    error: Option<String>,
    /// The limit that stopped the walk early; `None` when it reached every file.
    bound: Option<WalkBound>,
    skipped_foreign_mounts: usize,
    counts: ScopeFileCounts,
}

#[derive(Clone, Debug)]
pub struct GrepParams {
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub max_results: usize,
    pub path_exclusion: Option<GrepPathExclusion>,
}

#[derive(Clone, Copy, Debug, Default)]
#[doc(hidden)]
pub struct GrepExecutionPhaseTimings {
    pub snapshot_acquire: Duration,
    /// Regex decomposition is paid once per grep request, not once per root.
    pub query_decomposition: Duration,
    pub query: GrepQueryPhaseTimings,
    pub indexed_scope_has_files: Option<bool>,
    pub walk_counts: Option<ScopeFileCounts>,
}

impl GrepExecutionPhaseTimings {
    fn add(&mut self, other: Self) {
        self.snapshot_acquire += other.snapshot_acquire;
        self.query.trigram_lookup += other.query.trigram_lookup;
        self.query.pread_verify += other.query.pread_verify;
        self.query.post_filter += other.query.post_filter;
        self.query.candidate_count += other.query.candidate_count;
        self.query.bytes_verified += other.query.bytes_verified;
        self.walk_counts = match (self.walk_counts, other.walk_counts) {
            (Some(mut left), Some(right)) => {
                left.add(right);
                Some(left)
            }
            _ => None,
        };
        self.indexed_scope_has_files =
            match (self.indexed_scope_has_files, other.indexed_scope_has_files) {
                (Some(left), Some(right)) => Some(left || right),
                _ => None,
            };
    }
}

#[derive(Clone, Debug)]
pub struct GrepScope {
    pub roots: Vec<ResolvedRoot>,
    pub multi_root: bool,
    pub per_root_max: usize,
    pub explicit_single_file: bool,
}

#[derive(Clone, Debug)]
pub struct ResolvedRoot {
    pub search_root: PathBuf,
    pub filter_root: PathBuf,
    pub use_index: bool,
    pub is_external: bool,
    pub ignored_target: bool,
    pattern_project_root: Option<PathBuf>,
    authorized_task_artifact: bool,
    held_source: Option<HeldTextSource>,
    external_read_request: Option<(String, String, Option<PathBuf>)>,
    document_walk: Option<Arc<FallbackFiles>>,
}

#[derive(Clone)]
struct HeldTextSource(crate::data_layer::host::TextSource);

impl ResolvedRoot {
    pub(crate) fn uses_held_checkout(&self) -> bool {
        self.held_source.is_some()
    }

    fn path_filters(&self, filters: &PathFilters, is_file: bool) -> PathFilters {
        let Some(project) = &self.pattern_project_root else {
            return filters.clone();
        };
        let project_is_primary = self.filter_root == *project
            || crate::path_identity::normalize_path(&self.filter_root)
                == crate::path_identity::normalize_path(project);
        let secondary = if !project_is_primary {
            project
        } else if is_file {
            self.search_root.parent().unwrap_or(&self.search_root)
        } else {
            &self.search_root
        };
        if *secondary == self.filter_root {
            filters.clone()
        } else {
            filters.clone().with_secondary_filter_root(secondary)
        }
    }
}

impl std::fmt::Debug for HeldTextSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("HeldTextSource")
            .field(&self.0.view.root())
            .finish()
    }
}

pub fn project_root(ctx: &impl IndexHost) -> PathBuf {
    let project_root = ctx
        .config()
        .project_root
        .clone()
        .unwrap_or_else(|| env::current_dir().unwrap_or_default());
    crate::bounded_io::canonicalize(&project_root).unwrap_or(project_root)
}

/// The test-only finishing order for a path-ordered fallback batch, or
/// `None` (outside tests always) to search the batch in parallel.
fn path_batch_order_for_test(search_root: &Path) -> Option<bool> {
    #[cfg(any(test, feature = "test-support"))]
    {
        scan_order_for_test::get(search_root)
    }
    #[cfg(not(any(test, feature = "test-support")))]
    {
        let _ = search_root;
        None
    }
}

/// Test-only override of the order in which the files of a path-ordered
/// fallback batch finish: when set for a search root, the batch's files are
/// searched one at a time, forward or reversed, instead of in parallel.
#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod scan_order_for_test {
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Mutex, OnceLock};

    static ORDERS: OnceLock<Mutex<HashMap<PathBuf, bool>>> = OnceLock::new();

    #[doc(hidden)]
    pub fn set(root: &Path, reversed: bool) {
        if let Ok(mut orders) = ORDERS.get_or_init(Default::default).lock() {
            orders.insert(root.to_path_buf(), reversed);
        }
    }

    pub(crate) fn get(root: &Path) -> Option<bool> {
        ORDERS
            .get_or_init(Default::default)
            .lock()
            .ok()
            .and_then(|orders| orders.get(root).copied())
    }
}

#[doc(hidden)]
pub fn resolve_grep_scope(
    ctx: &impl IndexHost,
    paths: Option<&serde_json::Value>,
    max_results: usize,
    req_id: &str,
    session_id: &str,
    policy: &dyn ReadPolicy,
) -> Result<GrepScope, Response> {
    let project_root = project_root(ctx);
    resolve_grep_scope_for_root(
        project_root,
        paths,
        max_results,
        req_id,
        session_id,
        policy,
        &|session, root| ctx.explicit_task_artifacts(session, root),
        &|_| None,
        None,
    )
}

/// Resolve a grep request, keeping track of absent roots in an explicit array.
/// Other consumers of grep (such as semantic search) use strict resolution.
#[doc(hidden)]
pub fn resolve_partial_grep_scope(
    ctx: &impl IndexHost,
    paths: Option<&serde_json::Value>,
    max_results: usize,
    req_id: &str,
    session_id: &str,
    policy: &dyn ReadPolicy,
    held_source: &dyn Fn(&Path) -> Option<(PathBuf, crate::data_layer::host::TextSource)>,
) -> Result<(GrepScope, Vec<PathBuf>), Response> {
    let mut missing_roots = Vec::new();
    let scope = resolve_grep_scope_for_root(
        project_root(ctx),
        paths,
        max_results,
        req_id,
        session_id,
        policy,
        &|session, root| ctx.explicit_task_artifacts(session, root),
        held_source,
        Some(&mut missing_roots),
    )?;
    Ok((scope, missing_roots))
}

#[allow(clippy::too_many_arguments)]
fn resolve_grep_scope_for_root(
    project_root: PathBuf,
    paths: Option<&serde_json::Value>,
    max_results: usize,
    req_id: &str,
    session_id: &str,
    policy: &dyn ReadPolicy,
    explicit_task_artifacts: &dyn Fn(&str, &Path) -> Option<Vec<PathBuf>>,
    held_source: &dyn Fn(&Path) -> Option<(PathBuf, crate::data_layer::host::TextSource)>,
    missing_roots: Option<&mut Vec<PathBuf>>,
) -> Result<GrepScope, Response> {
    let validated_roots = std::cell::RefCell::new(HashSet::new());
    let validate = |candidate: &Path| {
        let path = policy.validate_read_path(req_id, session_id, candidate)?;
        // Some policy routes keep the caller's spelling. Only remember a
        // resolved path when canonicalization succeeded, not a lexical fallback.
        if let Ok(resolved) = crate::bounded_io::canonicalize(&path) {
            validated_roots.borrow_mut().insert(resolved);
        }
        Ok(path)
    };
    let search_roots = resolve_roots(paths, &project_root, req_id, validate, missing_roots)?;
    let validated_roots = validated_roots.into_inner();

    let mut explicit_single_file = false;
    for root in &search_roots {
        let Ok(metadata) = crate::bounded_io::metadata(root) else {
            return Err(missing_root_response(req_id, root));
        };
        explicit_single_file = search_roots.len() == 1
            && paths.is_some_and(|paths| !paths.is_null())
            && metadata.is_file();
    }

    // In a confined call, refuse a search root outside the confined root or
    // denied by the read policy before any walk starts there. A confined call
    // also skips the shortcut that answers from the session's own bash task
    // output files, because that shortcut reads them without walking.
    for search_root in &search_roots {
        crate::data_layer::read_fence::check_walk_root(req_id, search_root)?;
    }
    let confined = crate::data_layer::read_fence::active();
    let roots = search_roots
        .into_iter()
        .flat_map(|search_root| {
            let outputs = paths
                .filter(|paths| !confined && !paths.is_null())
                .and_then(|_| explicit_task_artifacts(session_id, &search_root));
            match outputs {
                Some(outputs) => {
                    let filter_root = if search_root.is_dir() {
                        search_root
                    } else {
                        search_root.parent().unwrap_or(&search_root).to_path_buf()
                    };
                    outputs
                        .into_iter()
                        .map(|path| (path, Some(filter_root.clone())))
                        .collect::<Vec<_>>()
                }
                None => vec![(search_root, None)],
            }
        })
        .map(|(search_root, task_filter_root)| {
            let scope = resolve_search_scope(&project_root, Some(&search_root.to_string_lossy()));
            let is_external = !scope.use_index;
            let ignored_target = !crate::data_layer::read_fence::active()
                && paths.is_some_and(|paths| !paths.is_null())
                && !is_same_directory(&scope.root, &project_root)
                && target_is_ignored(&scope.root);
            let authorized_task_artifact = task_filter_root.is_some();
            let held = (!confined
                && !explicit_single_file
                && !ignored_target
                && !authorized_task_artifact
                && paths.is_some_and(|paths| !paths.is_null()))
            .then(|| held_source(&scope.root))
            .flatten()
            .filter(|(root, _)| policy.validate_read_path(req_id, session_id, root).is_ok());
            let filter_root = if let Some(filter_root) = task_filter_root {
                filter_root
            } else if ignored_target {
                // Walk the ignored folder directly rather than querying the
                // parent session's repositories. Use the requested folder
                // and, for targets inside the project, the session folder.
                scope.root.clone()
            } else {
                compute_filter_root(&project_root, &scope.root, scope.use_index, is_external)
            };
            let external_read_request = is_external.then(|| {
                (
                    req_id.to_owned(),
                    session_id.to_owned(),
                    validated_roots.get(&scope.root).cloned(),
                )
            });
            ResolvedRoot {
                search_root: scope.root,
                filter_root,
                use_index: scope.use_index,
                is_external,
                ignored_target,
                pattern_project_root: scope.use_index.then(|| project_root.clone()),
                authorized_task_artifact,
                held_source: held.map(|(_, source)| HeldTextSource(source)),
                external_read_request,
                document_walk: None,
            }
        })
        .collect::<Vec<_>>();

    let multi_root = roots.len() > 1;
    let per_root_max = if multi_root {
        max_results.saturating_mul(2).max(max_results)
    } else {
        max_results
    };

    Ok(GrepScope {
        roots,
        multi_root,
        per_root_max,
        explicit_single_file,
    })
}

/// Runs one grep below a single starting path the way a request does once its
/// scope is resolved, without that resolution or its path checks, so tests
/// can show what the search itself does with a starting path.
#[cfg(all(unix, any(test, feature = "test-support")))]
#[doc(hidden)]
pub fn grep_root_for_test(ctx: &impl IndexHost, search_root: &Path, pattern: &str) -> GrepResult {
    let pattern = match crate::pattern_compile::compile(
        pattern,
        crate::pattern_compile::CompileOpts::default(),
    ) {
        crate::pattern_compile::CompileResult::Ok(compiled) => compiled,
        other => panic!("compile regex {pattern:?}: {other:?}"),
    };
    let scope = GrepScope {
        roots: vec![ResolvedRoot {
            search_root: search_root.to_path_buf(),
            filter_root: search_root.to_path_buf(),
            use_index: false,
            is_external: true,
            ignored_target: false,
            pattern_project_root: None,
            authorized_task_artifact: false,
            held_source: None,
            external_read_request: None,
            document_walk: None,
        }],
        multi_root: false,
        per_root_max: 16,
        explicit_single_file: false,
    };
    let params = GrepParams {
        include: Vec::new(),
        exclude: Vec::new(),
        max_results: 16,
        path_exclusion: None,
    };
    execute_profiled_with_filters(ctx, &pattern, &scope, &params, &PathFilters::default()).0
}

pub fn compute_filter_root(
    project_root: &Path,
    search_root: &Path,
    use_index: bool,
    is_external: bool,
) -> PathBuf {
    if is_external && !use_index {
        search_root.to_path_buf()
    } else {
        project_root.to_path_buf()
    }
}

#[doc(hidden)]
pub fn scope_has_files(scope: &GrepScope, filters: &PathFilters) -> Option<bool> {
    let mut unknown = false;
    for root in &scope.roots {
        // A starting path a confined walk may not use has nothing in scope.
        if !crate::data_layer::read_fence::admits_walk_root(&root.search_root) {
            continue;
        }
        // Naming a file overrides ignore files, not request path filters.
        if crate::bounded_io::metadata(&root.search_root).is_ok_and(|m| m.is_file()) {
            if explicit_file_matches(
                &root.filter_root,
                &root.search_root,
                &root.path_filters(filters, true),
            ) {
                return Some(true);
            }
            continue;
        }
        match bounded_scope_has_files(
            &root.filter_root,
            &root.search_root,
            &root.path_filters(filters, false),
            root.ignored_target,
        ) {
            Some(true) => return Some(true),
            None => unknown = true,
            Some(false) => {}
        }
    }
    if unknown {
        None
    } else {
        Some(false)
    }
}

/// Used for an empty indexed answer, whose catalog cannot count ignored files.
#[doc(hidden)]
pub fn scope_file_counts(scope: &GrepScope, filters: &PathFilters) -> Option<ScopeFileCounts> {
    let mut counts = ScopeFileCounts::default();
    for root in &scope.roots {
        let is_file = crate::bounded_io::metadata(&root.search_root).is_ok_and(|m| m.is_file());
        counts.add(diagnose_scope_counts(
            &root.filter_root,
            &root.search_root,
            &root.path_filters(filters, is_file),
            root.ignored_target,
        )?);
    }
    Some(counts)
}

/// Stop at the first eligible file; an exhausted probe cannot prove an empty scope.
fn bounded_scope_has_files(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    ignored_target: bool,
) -> Option<bool> {
    let filters = filters.clone();
    let filter_root = filter_root.to_path_buf();
    // The probe stops at the caller's deadline (with a margin to return),
    // so an oversized scope reports unknown instead of keeping a filesystem
    // helper occupied after the caller has given up.
    let deadline = crate::bounded_io::deadline_before_io_timeout(
        search_root,
        fallback_walk_budget(),
        FALLBACK_WALK_RETURN_MARGIN,
    );
    crate::bounded_io::run(search_root, None, move |search_root| {
        Ok(scope_has_files_unbounded(
            &filter_root,
            &search_root,
            &filters,
            ignored_target,
            deadline,
        ))
    })
    .ok()
    .flatten()
}

fn scope_has_files_unbounded(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    ignored_target: bool,
    deadline: Instant,
) -> Option<bool> {
    let coverage = WalkCoverage::default();
    let Some(builder) = fallback_target_walk_builder(
        search_root,
        coverage.clone(),
        ignored_target,
        false,
        WalkPaths::Matches(filter_root),
        filters,
    ) else {
        return Some(false);
    };
    let walker = builder.build();
    for (visited, entry) in walker.enumerate() {
        crate::tool_progress::report();
        if visited >= MAX_FALLBACK_WALK_FILES.saturating_mul(8)
            || Instant::now() >= deadline
            || crate::executor::current_job_cancelled()
        {
            return None;
        }
        let Ok(entry) = entry else {
            return None;
        };
        if entry.file_type().is_some_and(|kind| kind.is_file())
            && filters.matches(filter_root, entry.path())
        {
            return Some(true);
        }
    }
    coverage.complete().then_some(false)
}

pub fn execute(
    ctx: &impl IndexHost,
    pattern: &CompiledPattern,
    scope: &GrepScope,
    params: &GrepParams,
) -> GrepResult {
    execute_profiled(ctx, pattern, scope, params).0
}

pub(crate) fn execute_profiled(
    ctx: &impl IndexHost,
    pattern: &CompiledPattern,
    scope: &GrepScope,
    params: &GrepParams,
) -> (GrepResult, GrepExecutionPhaseTimings) {
    let _io_scope = crate::bounded_io::enter_if_absent(FALLBACK_WALK_BUDGET);
    let filters = build_path_filters(&params.include, &params.exclude).unwrap_or_default();
    execute_profiled_with_filters(ctx, pattern, scope, params, &filters)
}

pub(crate) fn execute_profiled_with_filters(
    ctx: &impl IndexHost,
    pattern: &CompiledPattern,
    scope: &GrepScope,
    params: &GrepParams,
    filters: &PathFilters,
) -> (GrepResult, GrepExecutionPhaseTimings) {
    execute_profiled_with_filters_in_order(
        ctx,
        pattern,
        scope,
        params,
        filters,
        GrepScanOrder::Arrival,
    )
}

/// [`execute_profiled_with_filters`] with a choice of which lines are kept
/// once the search passes `params.max_results`: the first found, or the
/// first by path and line.
#[doc(hidden)]
pub fn execute_profiled_with_filters_in_order(
    ctx: &impl IndexHost,
    pattern: &CompiledPattern,
    scope: &GrepScope,
    params: &GrepParams,
    filters: &PathFilters,
    order: GrepScanOrder,
) -> (GrepResult, GrepExecutionPhaseTimings) {
    let project_root = project_root(ctx);
    let query_started = Instant::now();
    let query = decompose_grep_pattern(pattern);
    let plan = CandidatePlan::new(pattern);
    let query_decomposition = query_started.elapsed();
    if scope.roots.len() == 1 {
        let (result, mut phases) = execute_root_profiled(
            ctx,
            pattern,
            &query,
            &plan,
            &scope.roots[0],
            params,
            filters,
            params.max_results,
            &project_root,
            order,
        );
        phases.query_decomposition = query_decomposition;
        return (result, phases);
    }

    let mut merge = merge::GrepMerge::new(&project_root, params.max_results);
    let mut phases: Option<GrepExecutionPhaseTimings> = None;
    for root in &scope.roots {
        let (result, root_phases) = execute_root_profiled(
            ctx,
            pattern,
            &query,
            &plan,
            root,
            params,
            filters,
            scope.per_root_max,
            &project_root,
            order,
        );
        merge.add(result);
        if let Some(phases) = phases.as_mut() {
            phases.add(root_phases);
        } else {
            phases = Some(root_phases);
        }
    }
    let mut phases = phases.unwrap_or_default();
    phases.query_decomposition = query_decomposition;
    (merge.finish(), phases)
}

fn resolve_roots(
    paths: Option<&serde_json::Value>,
    project_root: &Path,
    req_id: &str,
    validate: impl Fn(&Path) -> Result<PathBuf, Response>,
    missing_roots: Option<&mut Vec<PathBuf>>,
) -> Result<Vec<PathBuf>, Response> {
    let Some(paths) = paths else {
        return Ok(vec![resolve_search_scope(project_root, None).root]);
    };
    if paths.is_null() {
        return Ok(vec![resolve_search_scope(project_root, None).root]);
    }
    if let Some(path) = paths.as_str() {
        return match resolve_path_or_multi(path, project_root, validate, req_id)? {
            SearchPathResolution::Single(root) => Ok(vec![root]),
            SearchPathResolution::Multi(roots) => Ok(roots),
        };
    }
    if let Some(items) = paths.as_array() {
        let mut missing_roots = missing_roots.filter(|_| items.len() > 1);
        let mut first_missing = None;
        let mut roots = Vec::with_capacity(items.len());
        for item in items {
            let Some(path) = item.as_str() else {
                return Err(Response::error(
                    req_id,
                    "invalid_request",
                    "grep: path array entries must be strings",
                ));
            };
            let validated = match validate(Path::new(path)) {
                Ok(validated) => validated,
                Err(response) => {
                    let Some(missing) = missing_roots
                        .as_mut()
                        .filter(|_| response.data["code"] == "path_not_found")
                    else {
                        return Err(response);
                    };
                    // The policy found no target. Do not probe that path again:
                    // it might appear after the policy refused it.
                    missing.push(crate::path_identity::lexical_normalize(
                        &project_root.join(path),
                    ));
                    first_missing.get_or_insert(response);
                    continue;
                }
            };
            let raw = validated.to_string_lossy();
            let root = resolve_search_scope(project_root, Some(raw.as_ref())).root;
            if let Some(missing) = missing_roots.as_mut() {
                if crate::bounded_io::metadata(&root).is_err_and(|error| {
                    matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
                }) {
                    // Confinement must still refuse a forbidden root, even if
                    // another root exists and this one is absent.
                    crate::data_layer::read_fence::check_walk_root(req_id, &root)?;
                    first_missing.get_or_insert_with(|| missing_root_response(req_id, &root));
                    missing.push(root);
                    continue;
                }
            }
            roots.push(root);
        }
        if roots.is_empty() {
            if let Some(response) = first_missing {
                return Err(response);
            }
        }
        let roots = dedupe_nested_paths(roots);
        if roots.is_empty() {
            Ok(vec![resolve_search_scope(project_root, None).root])
        } else {
            Ok(roots)
        }
    } else {
        Err(Response::error(
            req_id,
            "invalid_request",
            "grep: path must be a string, array of strings, or null",
        ))
    }
}

fn missing_root_response(req_id: &str, root: &Path) -> Response {
    Response::error(
        req_id,
        "path_not_found",
        format!("grep: search path does not exist: {}", root.display()),
    )
}

fn explicit_file_matches(filter_root: &Path, file: &Path, filters: &PathFilters) -> bool {
    // A file used as its own filter root would have an empty relative path.
    let base = if filter_root == file {
        file.parent().unwrap_or(file)
    } else {
        filter_root
    };
    filters.matches(base, file)
}

#[cfg(feature = "test-support")]
thread_local! {
    static BEFORE_DIRECTORY_WALK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn with_before_directory_walk_for_test<R>(
    before_walk: impl FnOnce() + 'static,
    run: impl FnOnce() -> R,
) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            BEFORE_DIRECTORY_WALK.with_borrow_mut(|slot| *slot = None);
        }
    }

    BEFORE_DIRECTORY_WALK.with_borrow_mut(|slot| {
        assert!(slot.is_none());
        *slot = Some(Box::new(before_walk));
    });
    let _reset = Reset;
    run()
}

fn execute_root_profiled(
    ctx: &impl IndexHost,
    pattern: &CompiledPattern,
    query: &RegexQuery,
    plan: &CandidatePlan<'_>,
    root: &ResolvedRoot,
    params: &GrepParams,
    filters: &PathFilters,
    max_results: usize,
    project_root: &Path,
    order: GrepScanOrder,
) -> (GrepResult, GrepExecutionPhaseTimings) {
    // A confined search never starts outside its fence, whether at a named
    // file (read directly below, not walked) or at a directory.
    if !crate::data_layer::read_fence::admits_walk_root(&root.search_root) {
        return (
            empty_grep_result(IndexStatus::Fallback, false),
            GrepExecutionPhaseTimings::default(),
        );
    }
    // Explicit single-file scope: search the named file directly, bypassing the
    // trigram index and the gitignore/.aftignore-aware walk. Matches ripgrep,
    // where naming a file explicitly searches it even when it is gitignored,
    // .aftignored, or not yet indexed. Binary detection still applies.
    if crate::bounded_io::metadata(&root.search_root).is_ok_and(|m| m.is_file()) {
        let index_status = IndexStatus::Fallback;
        let filters = root.path_filters(filters, true);
        let result = if !explicit_file_matches(&root.filter_root, &root.search_root, &filters)
            || params
                .path_exclusion
                .is_some_and(|exclude| exclude(&root.search_root, project_root))
        {
            empty_grep_result(index_status, false)
        } else {
            grep_explicit_file_with_output(
                &root.search_root,
                pattern,
                max_results,
                index_status,
                root.authorized_task_artifact,
                order.kept_text(),
            )
        };
        return (result, GrepExecutionPhaseTimings::default());
    }
    let filters = &root.path_filters(filters, false);

    if crate::data_layer::read_fence::active()
        || aft_base::project_walk::WalkGuard::for_root(&root.search_root).is_active()
    {
        let mut counts = ScopeFileCounts::default();
        let result = fallback_for_root(
            ctx,
            project_root,
            root,
            pattern,
            filters,
            max_results,
            IndexStatus::Fallback,
            params.path_exclusion,
            &mut counts,
            order,
        );
        return (
            result,
            GrepExecutionPhaseTimings {
                walk_counts: Some(counts),
                ..Default::default()
            },
        );
    }

    let index_status = if (root.use_index || root.held_source.is_some()) && !root.ignored_target {
        let view = root.held_source.as_ref().map_or_else(
            || crate::data_layer::text_scope::text_view(ctx),
            |source| TextView::Ready(source.0.clone()),
        );
        match view {
            TextView::Ready(source) => {
                if let Some(answer) = execute_root_from_view(
                    ctx,
                    source,
                    pattern,
                    query,
                    plan,
                    root,
                    params,
                    filters,
                    max_results,
                    project_root,
                    order,
                ) {
                    return answer;
                }
                IndexStatus::Fallback
            }
            TextView::Building => IndexStatus::Building,
            TextView::Unavailable => IndexStatus::Fallback,
        }
    } else {
        IndexStatus::Fallback
    };

    let snapshot_started = Instant::now();
    #[cfg(feature = "test-support")]
    if let Some(before_walk) = BEFORE_DIRECTORY_WALK.with_borrow_mut(Option::take) {
        before_walk();
    }
    let snapshot_acquire = snapshot_started.elapsed();
    let mut counts = ScopeFileCounts::default();
    let result = fallback_for_root(
        ctx,
        project_root,
        root,
        pattern,
        filters,
        max_results,
        index_status,
        params.path_exclusion,
        &mut counts,
        order,
    );
    (
        result,
        GrepExecutionPhaseTimings {
            snapshot_acquire,
            walk_counts: Some(counts),
            ..GrepExecutionPhaseTimings::default()
        },
    )
}

fn fallback_for_root(
    ctx: &impl IndexHost,
    project_root: &Path,
    root: &ResolvedRoot,
    pattern: &CompiledPattern,
    filters: &PathFilters,
    max_results: usize,
    index_status: IndexStatus,
    path_exclusion: Option<GrepPathExclusion>,
    counts: &mut ScopeFileCounts,
    order: GrepScanOrder,
) -> GrepResult {
    let check = root
        .external_read_request
        .as_ref()
        .map(|(request, session, resolved)| {
            ctx.external_grep_member_check(request, session, resolved.as_deref())
        });
    fallback_grep_with_limits_counted(
        project_root,
        &root.search_root,
        &root.filter_root,
        pattern,
        filters,
        max_results,
        index_status,
        path_exclusion,
        fallback_walk_limit(),
        FALLBACK_WALK_BUDGET,
        counts,
        root.ignored_target,
        order,
        check.as_deref(),
        root.document_walk.as_deref(),
    )
}

/// [`execute_root_profiled`] answered from the data layer's view of the
/// checkout: the view names the candidate files, and today's indexed search
/// reads, matches, filters and orders them. `None` when the root is outside
/// the view's checkout, so today's path answers instead.
#[allow(clippy::too_many_arguments)]
fn execute_root_from_view(
    ctx: &impl IndexHost,
    source: crate::data_layer::host::TextSource,
    pattern: &CompiledPattern,
    query: &RegexQuery,
    plan: &CandidatePlan<'_>,
    root: &ResolvedRoot,
    params: &GrepParams,
    filters: &PathFilters,
    max_results: usize,
    project_root: &Path,
    order: GrepScanOrder,
) -> Option<(GrepResult, GrepExecutionPhaseTimings)> {
    let snapshot_started = Instant::now();
    let scope = crate::data_layer::text_scope::ViewScope::for_source(&source, &root.search_root)?;
    if !scope.is_whole_checkout() && !scope.has_files() {
        // The checkout holds no file under this explicitly named directory,
        // so walk it, as below when today's index lacks the directory.
        let mut counts = ScopeFileCounts::default();
        let result = fallback_for_root(
            ctx,
            project_root,
            root,
            pattern,
            filters,
            max_results,
            IndexStatus::Fallback,
            params.path_exclusion,
            &mut counts,
            order,
        );
        return Some((
            result,
            GrepExecutionPhaseTimings {
                snapshot_acquire: snapshot_started.elapsed(),
                walk_counts: Some(counts),
                ..GrepExecutionPhaseTimings::default()
            },
        ));
    }
    let snapshot = match scope.candidates_for(plan) {
        Ok(snapshot) => snapshot,
        Err(error) => {
            // A view that cannot be read fails the call with its cause; no
            // walk answers in its place.
            let error = error.to_string();
            ctx.note_view_load_failure("trigram", &error);
            return Some((
                failed_index_grep(std::io::Error::other(
                    crate::data_layer::status::view_load_failure_message(error),
                )),
                GrepExecutionPhaseTimings::default(),
            ));
        }
    };
    let snapshot_acquire = snapshot_started.elapsed();
    let held_filters;
    let filters = if root.held_source.is_some() {
        held_filters = filters.clone().with_filter_root(&root.filter_root);
        &held_filters
    } else {
        filters
    };
    let (result, query_timings) = match snapshot
        .search_grep_profiled_with_filters_and_query_in_order(
            pattern,
            query,
            filters,
            &root.search_root,
            max_results,
            params.path_exclusion,
            order,
        ) {
        Ok(result) => result,
        Err(error) => {
            return Some((
                failed_index_grep(error),
                GrepExecutionPhaseTimings::default(),
            ))
        }
    };
    Some((
        result,
        GrepExecutionPhaseTimings {
            snapshot_acquire,
            query_decomposition: Duration::ZERO,
            query: query_timings,
            indexed_scope_has_files: Some(scope.has_files_matching(filters)),
            walk_counts: None,
        },
    ))
}

/// True when both paths name the same directory, comparing the given forms
/// first and then their canonical forms (symlinks, `\\?\` prefixes).
#[doc(hidden)]
pub fn is_same_directory(left: &Path, right: &Path) -> bool {
    left == right
        || crate::bounded_io::canonicalize(left)
            .ok()
            .zip(crate::bounded_io::canonicalize(right).ok())
            .is_some_and(|(left, right)| left == right)
}

fn empty_grep_result(index_status: IndexStatus, fully_degraded: bool) -> GrepResult {
    GrepResult {
        index_sources_unavailable: false,
        index_read_gaps: Vec::new(),
        matches: Vec::new(),
        total_matches: 0,
        files_searched: 0,
        files_with_matches: 0,
        index_status,
        truncated: false,
        fully_degraded,
        engine_capped: false,
        walk_truncated: false,
        skipped_foreign_mounts: 0,
        missing_on_disk: 0,
        scan_deadline_reached: false,
        files_read_directly: 0,
        walk_bound: None,
        file_kinds: HashMap::new(),
    }
}

pub(crate) fn failed_index_grep(error: std::io::Error) -> GrepResult {
    let mut result = empty_grep_result(IndexStatus::Fallback, true);
    result.index_sources_unavailable = true;
    result.index_read_gaps.push(error.to_string());
    result
}

/// Grep a single explicitly-named file directly, bypassing the trigram index
/// and the gitignore/.aftignore-aware walk. Used when the caller's `path`
/// resolves to one existing file — ripgrep semantics: an explicitly-named file
/// is searched even when it is gitignored, `.aftignore`d, or not yet indexed.
/// Binary detection still applies; matched text is rendered lossily by
/// `fallback_search_file`.
#[cfg(test)]
fn grep_explicit_file(
    file: &Path,
    pattern: &CompiledPattern,
    max_results: usize,
    index_status: IndexStatus,
) -> GrepResult {
    grep_explicit_file_with_output(
        file,
        pattern,
        max_results,
        index_status,
        false,
        Default::default(),
    )
}

fn grep_explicit_file_with_output(
    file: &Path,
    pattern: &CompiledPattern,
    max_results: usize,
    index_status: IndexStatus,
    authorized_task_artifact: bool,
    kept_text: crate::large_read::MatchTextKept,
) -> GrepResult {
    let _io_scope = crate::bounded_io::enter_if_absent(FALLBACK_WALK_BUDGET);
    // A named file uses the request's remaining time, not a fresh walk budget.
    let deadline = GrepScanDeadline::after(FALLBACK_WALK_BUDGET);
    grep_explicit_file_until(
        file,
        pattern,
        max_results,
        index_status,
        authorized_task_artifact,
        &deadline,
        kept_text,
    )
}

fn grep_explicit_file_until(
    file: &Path,
    pattern: &CompiledPattern,
    max_results: usize,
    index_status: IndexStatus,
    authorized_task_artifact: bool,
    deadline: &GrepScanDeadline,
    kept_text: crate::large_read::MatchTextKept,
) -> GrepResult {
    let total_matches = AtomicUsize::new(0);
    let files_searched = AtomicUsize::new(0);
    let files_with_matches = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);
    let engine_capped = AtomicBool::new(false);
    let stop_after = max_results.saturating_mul(2);
    let job_cancellation = crate::executor::current_job_cancellation();
    let held_kinds = crate::file_kind::HeldKinds::default();
    let matches = fallback_search_file(
        &file.to_path_buf(),
        pattern,
        max_results,
        stop_after,
        &total_matches,
        &files_searched,
        &files_with_matches,
        &truncated,
        &engine_capped,
        job_cancellation.as_ref(),
        deadline,
        authorized_task_artifact,
        kept_text,
        // A call may search its own task output although project files at that
        // place are closed to it. Laying out the answer then judges the file
        // by what the call may open there.
        (!authorized_task_artifact).then_some(&held_kinds),
        true,
    );
    let engine_capped = engine_capped.load(Ordering::Relaxed);
    let files_searched = files_searched.load(Ordering::Relaxed);

    GrepResult {
        index_sources_unavailable: false,
        index_read_gaps: Vec::new(),
        total_matches: total_matches.load(Ordering::Relaxed),
        matches,
        files_searched,
        files_with_matches: files_with_matches.load(Ordering::Relaxed),
        index_status,
        truncated: truncated.load(Ordering::Relaxed),
        fully_degraded: false,
        engine_capped,
        walk_truncated: false,
        skipped_foreign_mounts: 0,
        missing_on_disk: 0,
        scan_deadline_reached: deadline.reached(),
        files_read_directly: files_searched,
        walk_bound: None,
        file_kinds: held_kinds.into_kinds(),
    }
}

/// Observations made inside the walker predicate, where rejected entries
/// cannot be recovered from the iterator.
#[derive(Clone, Default)]
#[doc(hidden)]
pub struct WalkCoverage {
    foreign_mounts: Arc<AtomicUsize>,
    first_error: Arc<Mutex<Option<String>>>,
}

impl WalkCoverage {
    #[doc(hidden)]
    pub fn skipped_foreign_mounts(&self) -> usize {
        self.foreign_mounts.load(Ordering::Relaxed)
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.first_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    #[doc(hidden)]
    pub fn record_error(&self, path: &Path, error: impl std::fmt::Display) {
        let reason = error.to_string();
        crate::bounded_io::note_skipped_file(path, &reason);
        self.first_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(reason);
    }

    #[doc(hidden)]
    pub fn complete(&self) -> bool {
        self.skipped_foreign_mounts() == 0 && self.error().is_none()
    }

    pub(crate) fn allows_device(
        &self,
        path: &Path,
        boundary: Option<&crate::walk_boundary::DeviceBoundary>,
    ) -> bool {
        match boundary.map(|boundary| boundary.should_descend(path)) {
            Some(Ok(false)) => {
                self.foreign_mounts.fetch_add(1, Ordering::Relaxed);
                false
            }
            Some(Err(error)) => {
                self.record_error(path, error);
                false
            }
            _ => true,
        }
    }

    #[cfg(windows)]
    fn allows_mount_point(
        &self,
        path: &Path,
        boundary: Option<&crate::walk_boundary::DeviceBoundary>,
    ) -> bool {
        match boundary.map(|boundary| boundary.skips_mount_point(path)) {
            Some(Ok(true)) => {
                self.foreign_mounts.fetch_add(1, Ordering::Relaxed);
                false
            }
            Some(Err(error)) => {
                self.record_error(path, error);
                false
            }
            _ => true,
        }
    }
}

/// The whole-project walker semantic search sweeps with. Confined calls never
/// run semantic search, so this walk does not check its starting path; grep,
/// glob and their scope probes use [`fallback_target_walk_builder`], which
/// does.
#[doc(hidden)]
pub fn fallback_project_walk_builder(
    search_root: &Path,
    coverage: WalkCoverage,
    filters: &PathFilters,
) -> aft_base::project_walk::GuardedWalkBuilder {
    target_walk_builder(
        search_root,
        coverage,
        false,
        false,
        WalkPaths::Unpruned(search_root),
        None,
        filters,
    )
}

#[derive(Clone, Copy)]
enum WalkPaths<'a> {
    Matches(&'a Path),
    NamesFirst(&'a Path),
    Unpruned(&'a Path),
}

impl<'a> WalkPaths<'a> {
    fn root(self) -> &'a Path {
        match self {
            Self::Matches(root) | Self::NamesFirst(root) | Self::Unpruned(root) => root,
        }
    }
}

/// The grep/glob directory walker for `search_root`, or `None` when a
/// confined walk may not start there (outside the confined root, or denied
/// by the read policy). The walker never filters its own starting path, so
/// that path is checked here, before anything under it is opened; callers
/// treat `None` as a walk that found nothing.
fn fallback_target_walk_builder(
    search_root: &Path,
    coverage: WalkCoverage,
    ignored_target: bool,
    ignore_ancestors: bool,
    paths: WalkPaths<'_>,
    filters: &PathFilters,
) -> Option<aft_base::project_walk::GuardedWalkBuilder> {
    if !crate::data_layer::read_fence::admits_walk_root(search_root) {
        return None;
    }
    Some(target_walk_builder(
        search_root,
        coverage,
        ignored_target,
        ignore_ancestors,
        paths,
        None,
        filters,
    ))
}

fn bounded_target_walk_entries<'a>(
    search_root: &'a Path,
    coverage: WalkCoverage,
    ignored_target: bool,
    ignore_ancestors: bool,
    paths: WalkPaths<'a>,
    filters: &'a PathFilters,
    shallow_first: bool,
) -> Option<impl Iterator<Item = Option<Result<ignore::DirEntry, ignore::Error>>> + 'a> {
    if !crate::data_layer::read_fence::admits_walk_root(search_root) {
        return None;
    }
    let passes = [shallow_first.then_some(true), Some(false)];
    let entries = passes.into_iter().flatten().flat_map(move |shallow| {
        let walker = target_walk_builder(
            search_root,
            coverage.clone(),
            ignored_target,
            ignore_ancestors,
            paths,
            shallow.then_some(1),
            filters,
        )
        .build();
        // Give the caller a chance to check its deadline before starting the
        // next walker, even if the first pass ended with ignored entries.
        walker
            .map(move |entry| (shallow, Some(entry)))
            .chain(std::iter::once((shallow, None)))
    });
    // Both passes start at the requested root so the recursive pass gets the
    // same ignore context. Publish depth-zero and depth-one entries only once.
    Some(
        entries.scan(HashMap::new(), move |shallow_errors, (shallow, entry)| {
            Some(entry.filter(|entry| match entry {
                Ok(entry) => shallow || !shallow_first || entry.depth() > 1,
                Err(error) if shallow => {
                    *shallow_errors.entry(error.to_string()).or_insert(0usize) += 1;
                    true
                }
                Err(error) if shallow_first && error.depth().is_none_or(|depth| depth <= 1) => {
                    match shallow_errors.get_mut(&error.to_string()) {
                        Some(count) if *count > 0 => {
                            *count -= 1;
                            false
                        }
                        _ => true,
                    }
                }
                Err(_) => true,
            }))
        }),
    )
}

/// The grep/glob directory walker for `search_root`; a confined walk checks
/// every entry below the starting path, but not the starting path itself.
fn target_walk_builder(
    search_root: &Path,
    coverage: WalkCoverage,
    ignored_target: bool,
    ignore_ancestors: bool,
    paths: WalkPaths<'_>,
    max_depth: Option<usize>,
    filters: &PathFilters,
) -> aft_base::project_walk::GuardedWalkBuilder {
    #[cfg(test)]
    TARGET_WALK_BUILDERS.with(|count| count.set(count.get() + 1));
    let mut builder = aft_base::project_walk::GuardedWalkBuilder::new(search_root);
    let boundary = crate::walk_boundary::DeviceBoundary::for_root(search_root)
        .inspect_err(|error| coverage.record_error(search_root, error))
        .ok();
    // A confined walk loads none of the crate's ignore files (see
    // `apply_project_ignore_rules`); it applies the confined root's own
    // ignore files here and checks every entry against the read policy.
    let confined = crate::data_layer::read_fence::ConfinedIgnoreRules::current(
        crate::data_layer::read_fence::SEARCH_IGNORE_FILES,
    );
    let sidecars = aft_base::live_db_files::WalkSidecarRefresh::default();
    let ignore_root = ignore_ancestors.then(|| search_root.to_path_buf());
    let filter_root = paths.root();
    let directory_filter = match paths {
        WalkPaths::Matches(root) | WalkPaths::NamesFirst(root) => {
            filters.fallback_walk_directory_filter(root)
        }
        WalkPaths::Unpruned(_) => None,
    };
    let floor_disclosure =
        crate::data_layer::read_fence::capture().for_floor_filter_root(filter_root, filters);
    let read_deny = crate::data_layer::read_fence::read_deny::current()
        .filter(|deny| confined.is_none() && !deny.below(search_root).is_empty());
    // A disappearing child mount can make ReadDir::drop panic on ENXIO and abort
    // the daemon, so never open directories outside this walk root's filesystem.
    builder
        .as_mut()
        .same_file_system(true)
        .hidden(false)
        .max_depth(max_depth);
    // Skip nested linked worktrees of this repository: their files are indexed
    // under their own roots, and walking them here duplicates every file.
    // The named starting path itself is always admitted (depth 0), so an
    // explicitly named target inside a worktree still walks, exactly like an
    // explicitly named ignored directory.
    let worktrees = crate::project_content::NestedWorktreeBoundary::for_root(search_root);
    let permission_root = search_root.to_path_buf();
    let filters = filters.clone();
    let active = crate::data_layer::read_fence::active();
    let early_names =
        (!active && matches!(paths, WalkPaths::NamesFirst(_))).then(|| filter_root.to_path_buf());
    let mut bounded_ignores = (!active)
        .then(|| crate::project_walk::BoundedIgnoreRules::for_root(search_root))
        .flatten();
    if ignore_ancestors {
        if let Some(rules) = &mut bounded_ignores {
            rules.discard_parents(search_root);
        }
    }
    crate::data_layer::ignore_rules::apply_project_ignore_rules(
        builder.as_mut(),
        search_root,
        if active {
            crate::project_walk::IgnoreFileAccess::Fenced
        } else {
            crate::project_walk::IgnoreFileAccess::Allowed
        },
    );
    builder.filter_entry(move |entry| {
        let file_type = entry.file_type();
        let is_dir = file_type.as_ref().is_some_and(std::fs::FileType::is_dir);
        if !filters.admits_walk_entry(entry.path(), is_dir)
            || (is_dir
                && entry.depth() > 0
                && directory_filter
                    .as_ref()
                    .is_some_and(|keep| !keep(entry.path())))
        {
            return false;
        }
        if !crate::bounded_io::walk_path(entry.path()) {
            return false;
        }
        if entry.depth() > 0
            && file_type.as_ref().is_some_and(std::fs::FileType::is_file)
            && early_names
                .as_ref()
                .is_some_and(|root| !filters.matches_include_name(root, entry.path()))
        {
            // Return the entry for the visit cap and progress accounting. The
            // loop rejects its name before it can become a result.
            return true;
        }
        let sidecars = confined
            .as_ref()
            .map_or(&sidecars, |rules| rules.sidecar_refresh());
        if crate::project_content::is_excluded_walk_entry(
            entry.path(),
            file_type.as_ref(),
            sidecars,
        ) {
            floor_disclosure.record_source_exclusion(entry.path());
            return false;
        }
        if crate::project_walk::walk_leaves_out(entry, &worktrees) {
            floor_disclosure.record_source_exclusion(entry.path());
            return false;
        }
        if !aft_base::task_entry::safe_task_entry(entry.path()) {
            return false;
        }
        if entry.depth() > 0
            && bounded_ignores
                .as_ref()
                .is_some_and(|rules| rules.is_ignored(entry.path(), is_dir))
        {
            return false;
        }
        let name = entry.file_name().to_string_lossy();
        let keep = if is_dir {
            !is_fallback_skipped_directory_name(&name)
        } else {
            !crate::os_metadata::is_os_metadata_file_name(entry.file_name())
        };
        if !keep {
            return false;
        }
        // Checked before the directory is opened, and only for entries
        // the walk would otherwise keep, so a denial is never counted for
        // a path the walk skips anyway. Symlinks are never followed, so
        // they need no read check.
        if let Some(confined) = &confined {
            let is_file = file_type.as_ref().is_some_and(std::fs::FileType::is_file);
            if entry.depth() > 0
                && (is_dir || is_file)
                && (match &ignore_root {
                    Some(root) => confined.is_ignored_below(entry.path(), is_dir, root),
                    None => confined.is_ignored(entry.path(), is_dir),
                } || !confined.admits(entry.path()))
            {
                return false;
            }
        }
        if entry.depth() > 0
            && read_deny
                .as_ref()
                .is_some_and(|deny| deny.leaves_out(entry.path()))
        {
            return false;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::FileTypeExt;
            if entry.depth() > 0
                && max_depth.is_none_or(|depth| entry.depth() < depth)
                && file_type.as_ref().is_some_and(|kind| kind.is_symlink_dir())
                && !coverage.allows_mount_point(entry.path(), boundary.as_ref())
            {
                return false;
            }
        }
        // A directory at the depth limit is only named, never opened.
        // Probing its contents would turn a shallow ignore comparison
        // into extra reads below the searched folder.
        if !is_dir || max_depth.is_some_and(|depth| entry.depth() >= depth) {
            return true;
        }
        (entry.depth() == 0 || coverage.allows_device(entry.path(), boundary.as_ref()))
            && crate::bounded_io::probe_walk_directory(&permission_root, entry.path())
                .inspect_err(|error| coverage.record_error(entry.path(), error))
                .is_ok()
    });
    if ignored_target {
        // Like outline, an explicitly ignored target also honors Git rules
        // without stopping at a nested repository's boundary, even inside a
        // Git work tree. The crate never filters depth zero, but still applies
        // its own precedence and pruning to every descendant.
        builder.as_mut().require_git(false);
    }
    if ignore_ancestors {
        // Naming an ignored folder overrides rules above it, not ignore files
        // inside it or the walker's built-in content and directory exclusions.
        builder
            .as_mut()
            .parents(false)
            .git_global(false)
            .git_exclude(false);
    }
    builder
}

#[doc(hidden)]
pub fn is_fallback_skipped_directory_name(name: &str) -> bool {
    matches!(
        name,
        "node_modules"
            | "target"
            | "venv"
            | ".venv"
            | ".git"
            | "__pycache__"
            | ".tox"
            | "dist"
            | "build"
    )
}

/// Used only to decide whether an explicitly named root is ignored. Descendant
/// filtering and precedence are owned by the ignore crate's walker.
#[derive(Clone, Default)]
struct TargetIgnoreRules {
    git: Vec<Arc<ignore::gitignore::Gitignore>>,
    plain: Vec<Arc<ignore::gitignore::Gitignore>>,
    aft: Vec<Arc<ignore::gitignore::Gitignore>>,
}

impl TargetIgnoreRules {
    fn for_root(root: &Path) -> Self {
        let mut rules = Self::default();
        let (global, _) = ignore::gitignore::GitignoreBuilder::new(root).build_global();
        if !global.is_empty() {
            rules.git.push(Arc::new(global));
        }
        if let Some((repo, exclude)) =
            crate::grep_executor::git_exclude::git_info_exclude_for_target(root)
        {
            Self::load(&mut rules.git, &repo, &exclude);
        }
        for ancestor in root.ancestors().collect::<Vec<_>>().into_iter().rev() {
            rules = rules.for_directory(ancestor);
        }
        rules
    }

    fn load(matchers: &mut Vec<Arc<ignore::gitignore::Gitignore>>, root: &Path, file: &Path) {
        if !aft_base::network_share::look::metadata(file).is_ok_and(|metadata| {
            metadata.is_file() && aft_base::cloud_files::content_is_local(file, &metadata)
        }) {
            return;
        }
        let mut builder = ignore::gitignore::GitignoreBuilder::new(root);
        let _ = builder.add(file);
        if let Ok(matcher) = builder.build() {
            matchers.push(Arc::new(matcher));
        }
    }

    fn for_directory(&self, directory: &Path) -> Self {
        let mut rules = self.clone();
        Self::load(&mut rules.git, directory, &directory.join(".gitignore"));
        Self::load(&mut rules.plain, directory, &directory.join(".ignore"));
        Self::load(&mut rules.aft, directory, &directory.join(".aftignore"));
        rules
    }

    /// Whether a rule matches `directory` itself, not one of its parents.
    fn ignores_directory(&self, directory: &Path) -> bool {
        [&self.aft, &self.plain, &self.git]
            .into_iter()
            .flat_map(|family| family.iter().rev())
            .map(|matcher| matcher.matched(directory, true))
            .find(|matched| !matched.is_none())
            .is_some_and(|matched| matched.is_ignore())
    }
}

#[doc(hidden)]
pub fn target_is_ignored(path: &Path) -> bool {
    crate::bounded_io::run(path, None, |path| Ok(target_is_ignored_unbounded(&path)))
        .unwrap_or(false)
}

/// Whether a search that starts at `outer` stays out of `inner`, a directory
/// below it, although naming `inner` on its own would search it: an ignore rule
/// matches a directory on the way, or a linked worktree of the same repository
/// begins there. Both paths are canonical. While the read fence is active, the
/// answer is `false`: a fenced search gives a named ignored directory no
/// special treatment, and this check must not open ignore files outside it.
fn walk_leaves_out_named_directory(outer: &Path, inner: &Path) -> bool {
    if crate::data_layer::read_fence::active() {
        return false;
    }
    let outer = outer.to_path_buf();
    crate::bounded_io::run(inner, None, move |inner| {
        Ok(walk_leaves_out_named_directory_unbounded(&outer, &inner))
    })
    .unwrap_or(false)
}

fn walk_leaves_out_named_directory_unbounded(outer: &Path, inner: &Path) -> bool {
    let Ok(below) = inner.strip_prefix(outer) else {
        return false;
    };
    let worktrees = crate::project_content::NestedWorktreeBoundary::for_root(outer);
    let bounded = crate::project_walk::BoundedIgnoreRules::for_root(outer);
    let mut rules = match bounded {
        Some(_) => TargetIgnoreRules::default(),
        None => TargetIgnoreRules::for_root(outer),
    };
    let mut directory = outer.to_path_buf();
    // One directory at a time, as a walk meets them. The rule that ignores
    // `outer` itself must not count, because `outer` is searched by name.
    for name in below.components() {
        directory.push(name);
        let ignored = match &bounded {
            Some(bounded) => bounded.is_ignored(&directory, true),
            None => rules.ignores_directory(&directory),
        };
        if ignored || worktrees.is_nested_worktree_root(&directory) {
            return true;
        }
        if bounded.is_none() {
            rules = rules.for_directory(&directory);
        }
    }
    false
}

/// Compare the walker's admitted names with one immediate directory listing.
/// The iterator is lazy so callers can stop before reading an oversized folder.
fn compared_directory_entries<'a>(
    directory: &Path,
    accepted: &'a HashSet<std::ffi::OsString>,
) -> std::io::Result<impl Iterator<Item = std::io::Result<(std::fs::DirEntry, bool)>> + 'a> {
    Ok(std::fs::read_dir(directory)?.map(move |entry| {
        entry.map(|entry| {
            let admitted = accepted.contains(&entry.file_name());
            (entry, admitted)
        })
    }))
}

/// Only ignored project content belongs in the disclosure. Repository pointers,
/// nested worktrees, OS metadata and AFT's storage are not searchable content;
/// naming those implementation details would add a line to every Git checkout.
fn is_disclosable_ignore_boundary(
    entry: &std::fs::DirEntry,
    kind: &std::fs::FileType,
    worktrees: &crate::project_content::NestedWorktreeBoundary,
) -> bool {
    entry.file_name() != ".git"
        && !crate::data_layer::read_fence::read_deny::holds(&entry.path())
        && !crate::project_content::is_excluded_with_file_type(&entry.path(), Some(kind))
        && !(kind.is_dir() && worktrees.is_nested_worktree_root(&entry.path()))
        && aft_base::task_entry::safe_task_entry(&entry.path())
}

/// Evidence is limited to the named folder's children, never ignored subtrees.
/// An incomplete accepted-name set cannot prove that a missing name was ignored.
#[cfg(any(test, feature = "test-hooks", feature = "test-support"))]
pub(crate) fn scope_ignored_entries(scope: &GrepScope) -> Option<IgnoredScopeEntries> {
    scope_ignored_entries_cancellable(scope, Arc::new(std::sync::atomic::AtomicBool::new(false)))
}

fn scope_ignored_entries_cancellable(
    scope: &GrepScope,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
) -> Option<IgnoredScopeEntries> {
    let [root] = scope.roots.as_slice() else {
        return None;
    };
    if cancelled.load(Ordering::Acquire) || root.ignored_target {
        return None;
    }
    bounded_ignored_entries(&root.filter_root, &root.search_root, cancelled)
}

/// The ignored entries directly inside `folder`, never those further down.
/// `None` when a limit was reached before they were known.
#[doc(hidden)]
pub fn folder_ignored_entries(folder: &Path) -> Option<IgnoredScopeEntries> {
    let cancelled = Arc::new(std::sync::atomic::AtomicBool::new(false));
    bounded_ignored_entries(folder, folder, cancelled)
}

fn bounded_ignored_entries(
    filter_root: &Path,
    search_root: &Path,
    cancelled: Arc<std::sync::atomic::AtomicBool>,
) -> Option<IgnoredScopeEntries> {
    if aft_db::read_fence::active() {
        return None;
    }
    let filter_root = filter_root.to_path_buf();
    let deadline = crate::bounded_io::deadline_before_io_timeout(
        search_root,
        fallback_walk_budget(),
        FALLBACK_WALK_RETURN_MARGIN,
    );
    if Instant::now() >= deadline {
        return None;
    }
    // This optional qualification must not turn already-found matches into an
    // I/O error. Honor the remaining request time, but keep probe failures out
    // of the search's recorded I/O failures and skipped-file reports.
    let budget =
        crate::bounded_io::Budget::after(deadline.saturating_duration_since(Instant::now()))
            .capped(deadline);
    crate::bounded_io::with_budget(Some(budget), || {
        if !crate::bounded_io::metadata(search_root).is_ok_and(|meta| meta.is_dir()) {
            return None;
        }
        let cancellation = crate::executor::current_job_cancellation();
        crate::bounded_io::run(search_root, None, move |search_root| {
            let _cancellation = cancellation.map(crate::executor::install_job_cancellation);
            Ok(ignored_entries_in_folder(
                &filter_root,
                &search_root,
                deadline,
                &cancelled,
            ))
        })
        .ok()
        .flatten()
    })
}

fn ignored_entries_in_folder(
    filter_root: &Path,
    search_root: &Path,
    deadline: Instant,
    cancelled: &std::sync::atomic::AtomicBool,
) -> Option<IgnoredScopeEntries> {
    let within_budget = || {
        !cancelled.load(Ordering::Acquire)
            && Instant::now() < deadline
            && !crate::executor::current_job_cancelled()
    };
    if !within_budget() {
        return None;
    }
    let coverage = WalkCoverage::default();
    let builder = target_walk_builder(
        search_root,
        coverage.clone(),
        false,
        false,
        WalkPaths::Unpruned(filter_root),
        Some(1),
        &PathFilters::default(),
    );
    let mut accepted = HashSet::new();
    for entry in builder.build() {
        if !within_budget() {
            return None;
        }
        let entry = entry.ok()?;
        if entry.depth() == 0 {
            continue;
        }
        if accepted.len() == MAX_IGNORE_PROBE_ENTRIES {
            return None;
        }
        accepted.insert(entry.file_name().to_os_string());
    }
    if !coverage.complete() {
        return None;
    }
    let worktrees = crate::project_content::NestedWorktreeBoundary::for_root(search_root);
    let guard = aft_base::project_walk::WalkGuard::for_root(search_root);
    let mut result = IgnoredScopeEntries::default();
    for (visited, entry) in compared_directory_entries(search_root, &accepted)
        .ok()?
        .enumerate()
    {
        if !within_budget() {
            return None;
        }
        if visited == MAX_IGNORE_PROBE_ENTRIES {
            result.truncated = true;
            break;
        }
        let (entry, admitted) = entry.ok()?;
        if admitted || guard.prunes(&entry.path()) {
            continue;
        }
        let kind = entry.file_type().ok()?;
        if !is_disclosable_ignore_boundary(&entry, &kind, &worktrees) {
            continue;
        }
        result.total += 1;
        let name = format!(
            "{}{}",
            entry.file_name().to_string_lossy(),
            if kind.is_dir() { "/" } else { "" }
        );
        // Retain only the first display names in lexical order, not every
        // ignored entry in a wide folder.
        let position = result.names.binary_search(&name).unwrap_or_else(|pos| pos);
        if position < MAX_IGNORED_SCOPE_NAMES {
            result.names.insert(position, name);
            if result.names.len() > MAX_IGNORED_SCOPE_NAMES {
                result.names.pop();
            }
        }
    }
    Some(result)
}

fn target_is_ignored_unbounded(path: &Path) -> bool {
    if crate::project_content::is_in_closed_cortexkit_data(path) {
        return false;
    }
    if let Some(rules) = crate::project_walk::BoundedIgnoreRules::for_root(path) {
        return rules.is_ignored_target(path, path.is_dir());
    }
    let root = path.parent().unwrap_or(path);
    let rules = TargetIgnoreRules::for_root(root);
    for family in [&rules.aft, &rules.plain, &rules.git] {
        for matcher in family.iter().rev() {
            let matched = matcher.matched_path_or_any_parents(path, path.is_dir());
            if !matched.is_none() {
                return matched.is_ignore();
            }
        }
    }
    false
}

/// The crate hides rejected entries before filter_entry is called. Only an
/// empty reply needs their count: collect accepted children with one walker,
/// then compare each accepted directory with its immediate on-disk entries.
/// One walker shares ignore state instead of reloading ancestor rules for
/// every directory. No ignored directory is opened to count its contents. The
/// explanation has a smaller budget than the result walk. Omit the counts
/// rather than report partial numbers when the scope exceeds that budget.
#[doc(hidden)]
pub fn diagnose_scope_counts(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    ignored_target: bool,
) -> Option<ScopeFileCounts> {
    let filters = filters.clone();
    let filter_root = filter_root.to_path_buf();
    let deadline = crate::bounded_io::deadline_before_io_timeout(
        search_root,
        fallback_walk_budget().min(Duration::from_secs(1)),
        FALLBACK_WALK_RETURN_MARGIN,
    );
    if Instant::now() >= deadline {
        return None;
    }
    // The explanation can fail in a folder that cannot affect the answer.
    // Keep failures and permission observations from the explanation out of the reply.
    let fence = aft_db::read_fence::capture().without_floor_disclosure();
    let budget = crate::bounded_io::with_budget(None, || {
        crate::bounded_io::Budget::after(deadline.saturating_duration_since(Instant::now()))
            .capped(deadline)
    });
    aft_db::read_fence::inherit(fence, || {
        crate::bounded_io::with_budget(Some(budget), || {
            crate::bounded_io::run(search_root, Some(deadline), move |search_root| {
                Ok(diagnose_scope_counts_unbounded(
                    &filter_root,
                    &search_root,
                    &filters,
                    ignored_target,
                    deadline,
                ))
            })
            .ok()
            .flatten()
        })
    })
}

fn diagnose_scope_counts_unbounded(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    ignored_target: bool,
    deadline: Instant,
) -> Option<ScopeFileCounts> {
    let coverage = WalkCoverage::default();
    let mut counts = ScopeFileCounts::default();
    let within_budget = |visited: usize| {
        visited < MAX_SCOPE_DIAGNOSTIC_ENTRIES
            && Instant::now() < deadline
            && !crate::executor::current_job_cancelled()
    };
    // A starting path a confined walk may not use has nothing in scope; it is
    // checked before the file test below, which would stat it.
    if !crate::data_layer::read_fence::admits_walk_root(search_root) {
        return Some(counts);
    }
    if search_root.is_file() {
        counts.examined = 1;
        if explicit_file_matches(filter_root, search_root, filters) {
            counts.eligible = 1;
        } else {
            counts.filtered = 1;
        }
        return Some(counts);
    }
    let Some(builder) = fallback_target_walk_builder(
        search_root,
        coverage.clone(),
        ignored_target,
        false,
        WalkPaths::Unpruned(filter_root),
        filters,
    ) else {
        return Some(counts);
    };
    let mut directories = HashMap::<PathBuf, HashSet<std::ffi::OsString>>::new();
    directories.insert(search_root.to_path_buf(), HashSet::new());
    for entry in builder.build() {
        if !within_budget(counts.entries_visited) {
            return None;
        }
        counts.entries_visited += 1;
        let entry = entry.ok()?;
        if entry.depth() > 0 {
            if let Some(parent) = entry.path().parent() {
                directories
                    .entry(parent.to_path_buf())
                    .or_default()
                    .insert(entry.file_name().to_os_string());
            }
        }
        if entry.file_type().is_some_and(|kind| kind.is_dir()) {
            directories.entry(entry.into_path()).or_default();
        }
    }
    if !coverage.complete() {
        return None;
    }
    for (directory, accepted) in directories {
        if !within_budget(counts.entries_visited) {
            return None;
        }
        // Account for the directory roots visited by the former depth-one
        // walkers too, keeping the diagnostic's entry allowance unchanged.
        if directory != search_root {
            counts.entries_visited += 1;
        }
        for entry in compared_directory_entries(&directory, &accepted).ok()? {
            if !within_budget(counts.entries_visited) {
                return None;
            }
            counts.entries_visited += 1;
            let (entry, admitted) = entry.ok()?;
            if !admitted && crate::data_layer::read_fence::read_deny::holds(&entry.path()) {
                // The reply counts denied paths apart, not among the ignored.
                continue;
            }
            let kind = entry.file_type().ok()?;
            if kind.is_file() {
                counts.examined += 1;
            }
            if !admitted {
                counts.ignored += 1;
                continue;
            }
            let path = entry.path();
            if kind.is_file() {
                if filters.matches(filter_root, &path) {
                    counts.eligible += 1;
                } else {
                    counts.filtered += 1;
                }
            }
        }
    }
    Some(counts)
}

/// Bounded project walk used when the trigram index is unavailable (grep/glob fallback).
#[doc(hidden)]
pub fn bounded_fallback_walk_files(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    tool: &'static str,
) -> FallbackWalkOutcome {
    bounded_fallback_walk_files_with_limits_target(
        WalkPaths::Matches(filter_root),
        search_root,
        filters,
        fallback_walk_limit(),
        fallback_walk_budget(),
        false,
        false,
        true,
        "index_unavailable",
        tool,
    )
}

#[doc(hidden)]
pub fn bounded_fallback_walk_files_for_target(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    ignored_target: bool,
    tool: &'static str,
) -> FallbackWalkOutcome {
    bounded_fallback_walk_files_with_limits_target(
        WalkPaths::Matches(filter_root),
        search_root,
        filters,
        fallback_walk_limit(),
        fallback_walk_budget(),
        ignored_target,
        false,
        true,
        "target",
        tool,
    )
}

#[doc(hidden)]
pub fn bounded_glob_walk_in_named_ignored_folder(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    ordinary_scope_is_ignored: Option<bool>,
) -> FallbackWalkOutcome {
    let budget = fallback_walk_budget();
    let started = Instant::now();
    let mut outcome = bounded_fallback_walk_files_with_limits_target(
        WalkPaths::Matches(filter_root),
        search_root,
        filters,
        fallback_walk_limit(),
        budget,
        true,
        true,
        true,
        "named_ignored",
        "glob",
    );
    if let Some(ignored_target) = ordinary_scope_is_ignored {
        // The extra scope uses the usual ignore rules and the time left over
        // from the named walk, not a second full walk budget.
        if !outcome.walk_time_limit_reached {
            let ordinary = bounded_fallback_walk_files_with_limits_target(
                WalkPaths::Matches(filter_root),
                filter_root,
                filters,
                fallback_walk_limit(),
                budget.saturating_sub(started.elapsed()),
                ignored_target,
                false,
                true,
                "target",
                "glob",
            );
            outcome.files.extend(ordinary.files);
            outcome.error = outcome.error.or(ordinary.error);
            outcome.walk_truncated |= ordinary.walk_truncated;
            outcome.walk_time_limit_reached |= ordinary.walk_time_limit_reached;
            outcome.walk_entry_limit_reached |= ordinary.walk_entry_limit_reached;
            outcome.entries_visited += ordinary.entries_visited;
            outcome.skipped_foreign_mounts += ordinary.skipped_foreign_mounts;
        }
    }
    outcome
}

/// Every file of `root` that the filters admit, source files before all
/// others. A walk that runs out of time returns the files it reached.
#[doc(hidden)]
pub fn source_first_fallback_walk_files(
    root: &Path,
    deadline: Instant,
    filters: &PathFilters,
) -> FallbackWalkOutcome {
    let started = Instant::now();
    let mut files = Vec::new();
    let mut other_files = Vec::new();
    let mut entries_visited = 0;
    let coverage = WalkCoverage::default();
    let mut walk_truncated = false;
    let mut walk_time_limit_reached = false;
    let builder = target_walk_builder(
        root,
        coverage.clone(),
        false,
        false,
        WalkPaths::Unpruned(root),
        None,
        filters,
    );
    for entry in builder.build() {
        entries_visited += 1;
        crate::tool_progress::report();
        if Instant::now() >= deadline {
            walk_truncated = true;
            walk_time_limit_reached = true;
            break;
        }
        if crate::executor::current_job_cancelled() {
            walk_truncated = true;
            break;
        }
        let Ok(entry) = entry else { continue };
        if entry.file_type().is_some_and(|kind| kind.is_file()) {
            if is_fallback_source_path(entry.path()) {
                files.push(entry.into_path());
            } else {
                other_files.push(entry.into_path());
            }
        }
    }
    files.append(&mut other_files);
    let outcome = FallbackWalkOutcome {
        error: None,
        files,
        walk_truncated,
        walk_time_limit_reached,
        walk_entry_limit_reached: false,
        skipped_foreign_mounts: coverage.skipped_foreign_mounts(),
        entries_visited,
    };
    log_walk_outcome("source_first", "unknown", root, started, &outcome);
    outcome
}

#[doc(hidden)]
pub fn is_fallback_source_path(path: &Path) -> bool {
    use crate::parser::LangId;
    crate::parser::detect_language(path).is_some_and(|language| {
        !matches!(
            language,
            LangId::Markdown | LangId::Json | LangId::Yaml | LangId::Toml
        )
    })
}

#[doc(hidden)]
pub fn bounded_fallback_walk_files_with_limits(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    max_files: usize,
    budget: Duration,
) -> FallbackWalkOutcome {
    bounded_fallback_walk_files_with_limits_target(
        WalkPaths::Matches(filter_root),
        search_root,
        filters,
        max_files,
        budget,
        false,
        false,
        // Search can consume the bounded candidate set in walk order when
        // the deadline expires. Keep that traversal unchanged.
        false,
        "bounded",
        "unknown",
    )
}

fn bounded_fallback_walk_files_with_limits_target(
    paths: WalkPaths<'_>,
    search_root: &Path,
    filters: &PathFilters,
    max_files: usize,
    budget: Duration,
    ignored_target: bool,
    ignore_ancestors: bool,
    shallow_first: bool,
    reason: &'static str,
    tool: &'static str,
) -> FallbackWalkOutcome {
    let started = Instant::now();
    let filter_root = paths.root().to_path_buf();
    let early_names = matches!(paths, WalkPaths::NamesFirst(_));
    let filters = filters.clone();
    let entry_delay = fallback_walk_entry_delay();
    #[cfg(test)]
    let deadline_at_sort = WALK_DEADLINE_AT_SORT.replace(false);
    #[cfg(any(test, feature = "test-support"))]
    let deadline_after_matches = WALK_DEADLINE_AFTER_MATCHES.with(std::cell::Cell::get);
    let deadline = Instant::now() + budget;
    let deadline = crate::bounded_io::current().map_or(deadline, |b| {
        b.deadline
            .checked_sub(FALLBACK_WALK_RETURN_MARGIN)
            .unwrap_or(b.deadline)
            .min(deadline)
    });
    let (mut outcome, partial) = crate::bounded_io::run_walk(
        search_root,
        Some(deadline),
        FallbackWalkOutcome {
            error: None,
            files: Vec::new(),
            walk_truncated: false,
            walk_time_limit_reached: false,
            walk_entry_limit_reached: false,
            skipped_foreign_mounts: 0,
            entries_visited: 0,
        },
        move |search_root, progress| {
            walk_files_unbounded(
                if early_names {
                    WalkPaths::NamesFirst(&filter_root)
                } else {
                    WalkPaths::Matches(&filter_root)
                },
                &search_root,
                &filters,
                max_files,
                deadline,
                ignored_target,
                ignore_ancestors,
                shallow_first,
                entry_delay,
                #[cfg(test)]
                deadline_at_sort,
                #[cfg(any(test, feature = "test-support"))]
                deadline_after_matches,
                &progress,
            )
        },
    );
    if partial.incomplete {
        outcome.walk_truncated = true;
        outcome.walk_time_limit_reached = partial.time_limit;
    }
    log_walk_outcome(reason, tool, search_root, started, &outcome);
    outcome
}

fn log_walk_outcome(
    reason: &'static str,
    tool: &'static str,
    root: &Path,
    started: Instant,
    outcome: &FallbackWalkOutcome,
) {
    log_fallback_walk(WalkLog {
        reason,
        root: root.to_path_buf(),
        tool,
        entries: outcome.entries_visited,
        files: outcome.files.len(),
        elapsed_ms: started.elapsed().as_millis(),
        entry_limit: outcome.walk_entry_limit_reached,
        time_limit: outcome.walk_time_limit_reached,
        count: 1,
    });
}

fn walk_files_unbounded(
    paths: WalkPaths<'_>,
    search_root: &Path,
    filters: &PathFilters,
    max_files: usize,
    deadline: Instant,
    ignored_target: bool,
    ignore_ancestors: bool,
    shallow_first: bool,
    entry_delay: Duration,
    #[cfg(test)] deadline_at_sort: bool,
    #[cfg(any(test, feature = "test-support"))] deadline_after_matches: Option<usize>,
    progress: &crate::bounded_io::WalkProgress<FallbackWalkOutcome>,
) -> std::io::Result<FallbackWalkOutcome> {
    let coverage = WalkCoverage::default();
    // Check admission before the file test below stats the starting path.
    let Some(mut walker) = bounded_target_walk_entries(
        search_root,
        coverage.clone(),
        ignored_target,
        ignore_ancestors,
        paths,
        filters,
        shallow_first,
    ) else {
        return Ok(FallbackWalkOutcome {
            error: Some(std::io::Error::from(std::io::ErrorKind::PermissionDenied).to_string()),
            files: Vec::new(),
            walk_truncated: false,
            walk_time_limit_reached: false,
            walk_entry_limit_reached: false,
            skipped_foreign_mounts: 0,
            entries_visited: 0,
        });
    };
    let filter_root = paths.root();
    let filter_root = if filter_root == search_root && search_root.is_file() {
        search_root.parent().unwrap_or(search_root)
    } else {
        filter_root
    };
    let mut files = Vec::new();
    let mut walk_truncated = false;
    let mut walk_time_limit_reached = false;
    let mut walk_entry_limit_reached = false;
    let mut entries_visited = 0usize;

    loop {
        // A test can end the walk here after a number of matches, standing in
        // for a deadline that passes at this point on any runner.
        #[cfg(any(test, feature = "test-support"))]
        let test_deadline = deadline_after_matches.is_some_and(|limit| files.len() >= limit);
        #[cfg(not(any(test, feature = "test-support")))]
        let test_deadline = false;
        // Stop between entries; if `next` blocks, the caller can still take
        // the published prefix without waiting for the iterator to return.
        if test_deadline || Instant::now() >= deadline || progress.stopped() {
            walk_truncated = true;
            walk_time_limit_reached = true;
            break;
        }
        let Some(entry) = walker.next() else {
            break;
        };
        let Some(entry) = entry else { continue };
        entries_visited += 1;
        progress.update(|snapshot| {
            snapshot.entries_visited = entries_visited;
            snapshot.skipped_foreign_mounts = coverage.skipped_foreign_mounts();
        });
        if entries_visited > max_files.saturating_mul(8).max(1024) {
            walk_truncated = true;
            walk_entry_limit_reached = true;
            break;
        }
        let entry = match entry {
            Ok(entry) => entry,
            Err(cause) => {
                coverage.record_error(search_root, cause);
                progress.update(|snapshot| snapshot.error = coverage.error());
                continue;
            }
        };
        if !entry
            .file_type()
            .map_or(false, |file_type| file_type.is_file())
        {
            continue;
        }
        let path = entry.into_path();
        if (!matches!(paths, WalkPaths::NamesFirst(_))
            || filters.matches_include_name(filter_root, &path))
            && filters.matches(filter_root, &path)
        {
            if files.len() >= max_files {
                walk_truncated = true;
                break;
            }
            files.push(path);
            progress.update(|snapshot| snapshot.files.push(files.last().unwrap().clone()));
            if !entry_delay.is_zero() {
                std::thread::sleep(entry_delay);
            }
        }
    }

    if !walk_time_limit_reached {
        // Unreachable for a timed-out walk while the guard above holds; the
        // count lets a test notice if a timed-out walk ever gets here.
        #[cfg(any(test, feature = "test-support"))]
        if walk_time_limit_reached {
            TIMED_OUT_WALK_SORTS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        #[cfg(test)]
        if deadline_at_sort {
            return Err(crate::bounded_io::walk_deadline_error_for_test());
        }
        sort_walked_paths_by_mtime_desc(&mut files, filter_root);
    }
    // When the test hook stopped the walk, its real deadline has not passed,
    // so `run_walk` would treat the walk as complete. Report the stop as the
    // elapsed deadline a real stop at this point implies: the caller then keeps
    // the published paths and adds the time-limit gap, as it does for real.
    #[cfg(any(test, feature = "test-support"))]
    if walk_time_limit_reached && deadline_after_matches.is_some_and(|limit| files.len() >= limit) {
        return Err(crate::bounded_io::walk_deadline_error_for_test());
    }
    Ok(FallbackWalkOutcome {
        error: coverage.error(),
        files,
        walk_truncated,
        walk_time_limit_reached,
        walk_entry_limit_reached,
        skipped_foreign_mounts: coverage.skipped_foreign_mounts(),
        entries_visited,
    })
}

#[derive(Debug)]
struct FallbackFiles {
    files: Vec<(PathBuf, bool, usize)>,
    progress: FallbackWalkProgress,
}

fn collect_fallback_walk(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    project_root: &Path,
    path_exclusion: Option<GrepPathExclusion>,
    max_files: usize,
    budget: Duration,
    ignored_target: bool,
    classify_members: bool,
    shallow_first: bool,
) -> FallbackFiles {
    let started = Instant::now();
    let filter_root = filter_root.to_path_buf();
    let project_root = project_root.to_path_buf();
    let filters = filters.clone();
    let cancellation = crate::executor::current_job_cancellation();
    let entry_delay = fallback_walk_entry_delay();
    let (walked, partial) = crate::bounded_io::run_walk(
        search_root,
        Some(Instant::now() + budget),
        (
            Vec::<(PathBuf, bool, usize)>::new(),
            FallbackWalkProgress::default(),
        ),
        move |search_root, snapshot| {
            let mut files = Vec::new();
            let progress = walk_each_file_unbounded(
                &filter_root,
                &search_root,
                &filters,
                &project_root,
                path_exclusion,
                max_files,
                budget,
                &mut |path, entry| {
                    // This walker does not follow linked directories. A
                    // regular file with one name can be judged by path alone.
                    let single_name = classify_members
                        && matches!(
                            aft_base::file_identity::symlink_metadata_with_link_count(path),
                            Ok((metadata, 1)) if metadata.is_file()
                        );
                    files.push((path.clone(), single_name, entry));
                    snapshot.update(|state| state.0.push((path.clone(), single_name, entry)));
                    if !entry_delay.is_zero() {
                        std::thread::sleep(entry_delay);
                    }
                },
                ignored_target,
                shallow_first,
                cancellation.as_ref(),
                &snapshot,
            );
            Ok((files, progress))
        },
    );
    let (files, mut progress) = walked;
    if partial.incomplete {
        progress.bound = Some(WalkBound::TimeBudget);
    }
    log_fallback_walk(WalkLog {
        reason: "streaming_grep",
        root: search_root.to_path_buf(),
        tool: "grep",
        entries: progress.counts.entries_visited,
        files: files.len(),
        elapsed_ms: started.elapsed().as_millis(),
        entry_limit: false,
        time_limit: progress.bound == Some(WalkBound::TimeBudget),
        count: 1,
    });
    FallbackFiles { files, progress }
}

fn walk_each_file_unbounded<F: FnMut(&PathBuf, usize)>(
    filter_root: &Path,
    search_root: &Path,
    filters: &PathFilters,
    project_root: &Path,
    path_exclusion: Option<GrepPathExclusion>,
    max_files: usize,
    budget: Duration,
    on_file: &mut F,
    ignored_target: bool,
    shallow_first: bool,
    cancellation: Option<&crate::executor::JobCancellation>,
    snapshot: &crate::bounded_io::WalkProgress<(Vec<(PathBuf, bool, usize)>, FallbackWalkProgress)>,
) -> FallbackWalkProgress {
    let started = Instant::now();
    let mut files_seen = 0usize;
    let mut counts = ScopeFileCounts::default();
    let coverage = WalkCoverage::default();
    let Some(mut walker) = bounded_target_walk_entries(
        search_root,
        coverage.clone(),
        ignored_target,
        false,
        WalkPaths::Matches(filter_root),
        filters,
        shallow_first,
    ) else {
        return FallbackWalkProgress {
            error: Some(std::io::Error::from(std::io::ErrorKind::PermissionDenied).to_string()),
            ..Default::default()
        };
    };
    loop {
        if snapshot.stopped() {
            return FallbackWalkProgress {
                error: coverage.error(),
                bound: Some(WalkBound::TimeBudget),
                skipped_foreign_mounts: coverage.skipped_foreign_mounts(),
                counts,
            };
        }
        let Some(entry) = walker.next() else {
            break;
        };
        let Some(entry) = entry else { continue };
        counts.entries_visited += 1;
        snapshot.update(|state| {
            state.1.counts = counts;
            state.1.skipped_foreign_mounts = coverage.skipped_foreign_mounts();
        });
        let entry = match entry {
            Ok(entry) => entry,
            Err(cause) => {
                coverage.record_error(search_root, cause);
                snapshot.update(|state| state.1.error = coverage.error());
                continue;
            }
        };
        if cancellation.is_some_and(|token| token.cancel_requested_before_commit()) {
            return FallbackWalkProgress {
                error: coverage.error(),
                bound: Some(WalkBound::Cancelled),
                skipped_foreign_mounts: coverage.skipped_foreign_mounts(),
                counts,
            };
        }
        if started.elapsed() >= budget {
            return FallbackWalkProgress {
                error: coverage.error(),
                bound: Some(WalkBound::TimeBudget),
                skipped_foreign_mounts: coverage.skipped_foreign_mounts(),
                counts,
            };
        }
        if !entry
            .file_type()
            .map_or(false, |file_type| file_type.is_file())
        {
            continue;
        }
        counts.examined += 1;
        snapshot.update(|state| state.1.counts = counts);
        let path = entry.into_path();
        if path_exclusion.is_some_and(|exclude| exclude(&path, project_root)) {
            counts.filtered += 1;
            continue;
        }
        if filters.matches(filter_root, &path) {
            counts.eligible += 1;
            snapshot.update(|state| state.1.counts = counts);
            files_seen += 1;
            if files_seen > max_files {
                return FallbackWalkProgress {
                    error: coverage.error(),
                    bound: Some(WalkBound::FileLimit(max_files)),
                    skipped_foreign_mounts: coverage.skipped_foreign_mounts(),
                    counts,
                };
            }
            on_file(&path, counts.entries_visited);
        } else {
            counts.filtered += 1;
        }
    }
    FallbackWalkProgress {
        error: coverage.error(),
        bound: None,
        skipped_foreign_mounts: coverage.skipped_foreign_mounts(),
        counts,
    }
}

pub fn weakest_index_status(left: IndexStatus, right: IndexStatus) -> IndexStatus {
    match (left, right) {
        (IndexStatus::Disabled, _) | (_, IndexStatus::Disabled) => IndexStatus::Disabled,
        (IndexStatus::Fallback, _) | (_, IndexStatus::Fallback) => IndexStatus::Fallback,
        (IndexStatus::Building, _) | (_, IndexStatus::Building) => IndexStatus::Building,
        (IndexStatus::Ready, IndexStatus::Ready) => IndexStatus::Ready,
    }
}

/// Hidden entry for `search_startup_bench` timing (fallback grep path).
#[doc(hidden)]
pub fn fallback_grep_bench(
    project_root: &Path,
    search_root: &Path,
    filter_root: &Path,
    pattern: &CompiledPattern,
    include: &[String],
    exclude: &[String],
    max_results: usize,
) -> GrepResult {
    let filters = build_path_filters(include, exclude).unwrap_or_default();
    fallback_grep(
        project_root,
        search_root,
        filter_root,
        pattern,
        &filters,
        max_results,
        IndexStatus::Fallback,
        None,
    )
}

fn fallback_grep(
    project_root: &Path,
    search_root: &Path,
    filter_root: &Path,
    pattern: &CompiledPattern,
    filters: &PathFilters,
    max_results: usize,
    index_status: IndexStatus,
    path_exclusion: Option<GrepPathExclusion>,
) -> GrepResult {
    fallback_grep_counted(
        project_root,
        search_root,
        filter_root,
        pattern,
        filters,
        max_results,
        index_status,
        path_exclusion,
        &mut ScopeFileCounts::default(),
        false,
        GrepScanOrder::Arrival,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn fallback_grep_counted(
    project_root: &Path,
    search_root: &Path,
    filter_root: &Path,
    pattern: &CompiledPattern,
    filters: &PathFilters,
    max_results: usize,
    index_status: IndexStatus,
    path_exclusion: Option<GrepPathExclusion>,
    counts: &mut ScopeFileCounts,
    ignored_target: bool,
    order: GrepScanOrder,
) -> GrepResult {
    fallback_grep_with_limits_counted(
        project_root,
        search_root,
        filter_root,
        pattern,
        filters,
        max_results,
        index_status,
        path_exclusion,
        fallback_walk_limit(),
        FALLBACK_WALK_BUDGET,
        counts,
        ignored_target,
        order,
        None,
        None,
    )
}

/// [`fallback_grep`] with explicit walk limits: at most `max_files` eligible
/// files, and `budget` of wall-clock time for walking and searching them.
#[allow(clippy::too_many_arguments)]
#[cfg(any(test, feature = "test-support"))]
pub fn fallback_grep_with_limits(
    project_root: &Path,
    search_root: &Path,
    filter_root: &Path,
    pattern: &CompiledPattern,
    filters: &PathFilters,
    max_results: usize,
    index_status: IndexStatus,
    path_exclusion: Option<GrepPathExclusion>,
    max_files: usize,
    budget: Duration,
) -> GrepResult {
    fallback_grep_with_limits_counted(
        project_root,
        search_root,
        filter_root,
        pattern,
        filters,
        max_results,
        index_status,
        path_exclusion,
        max_files,
        budget,
        &mut ScopeFileCounts::default(),
        false,
        GrepScanOrder::Arrival,
        None,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn fallback_grep_with_limits_counted(
    project_root: &Path,
    search_root: &Path,
    filter_root: &Path,
    pattern: &CompiledPattern,
    filters: &PathFilters,
    max_results: usize,
    index_status: IndexStatus,
    path_exclusion: Option<GrepPathExclusion>,
    max_files: usize,
    budget: Duration,
    counts: &mut ScopeFileCounts,
    ignored_target: bool,
    order: GrepScanOrder,
    can_read: Option<&dyn Fn(&Path, bool) -> bool>,
    document_walk: Option<&FallbackFiles>,
) -> GrepResult {
    #[cfg(any(test, feature = "test-support"))]
    note_fallback_walk_for_test();
    let _io_scope = crate::bounded_io::enter_if_absent(budget);
    let total_matches = AtomicUsize::new(0);
    let files_searched = AtomicUsize::new(0);
    let files_with_matches = AtomicUsize::new(0);
    let truncated = AtomicBool::new(false);
    let engine_capped = AtomicBool::new(false);
    let stop_after = max_results.saturating_mul(2);
    let stop_scan = Arc::new(AtomicBool::new(false));
    let scan_deadline = GrepScanDeadline::after(budget);
    let job_cancellation = crate::executor::current_job_cancellation();

    let mut matches = Vec::new();
    let mut batch: Vec<PathBuf> = Vec::with_capacity(256);
    // Files for a path-ordered scan, searched one at a time after the walk.
    let mut ordered: Vec<PathBuf> = Vec::new();
    let io_budget = crate::bounded_io::capture();
    let alloc_label = crate::alloc_trace::carry();
    let confinement = crate::data_layer::read_fence::capture();
    let held_kinds = crate::file_kind::HeldKinds::default();

    let flush_batch = |batch: &mut Vec<PathBuf>, matches: &mut Vec<GrepMatch>| {
        if batch.is_empty() {
            return;
        }
        let chunk = std::mem::take(batch);
        let partial: Vec<GrepMatch> = chunk
            .par_iter()
            .map_init(
                || {
                    (
                        crate::bounded_io::enter(io_budget.clone()),
                        alloc_label.enter(),
                    )
                },
                |_scope, file| {
                    crate::data_layer::read_fence::inherit(confinement.clone(), || {
                        #[cfg(test)]
                        assert_eq!(
                            crate::data_layer::read_fence::capture(),
                            confinement,
                            "grep scan worker lost the confinement fence"
                        );
                        if stop_scan.load(Ordering::Relaxed)
                            || scan_deadline.passed()
                            || job_cancellation
                                .as_ref()
                                .is_some_and(|token| token.cancel_requested_before_commit())
                        {
                            return None;
                        }
                        let file_matches = fallback_search_file(
                            file,
                            pattern,
                            max_results,
                            stop_after,
                            &total_matches,
                            &files_searched,
                            &files_with_matches,
                            &truncated,
                            &engine_capped,
                            job_cancellation.as_ref(),
                            &scan_deadline,
                            false,
                            order.kept_text(),
                            None,
                            false,
                        );
                        if let Some(token) = &job_cancellation {
                            token.report_progress();
                        }
                        if truncated.load(Ordering::Relaxed)
                            && total_matches.load(Ordering::Relaxed) >= stop_after
                        {
                            stop_scan.store(true, Ordering::Relaxed);
                        }
                        (!file_matches.is_empty()).then_some(file_matches)
                    })
                },
            )
            .filter_map(|matches| matches)
            .flatten()
            .collect();
        matches.extend(partial);
    };

    let walked;
    let walk = if let Some(walk) = document_walk {
        walk
    } else {
        walked = collect_fallback_walk(
            filter_root,
            search_root,
            filters,
            project_root,
            path_exclusion,
            max_files,
            budget,
            ignored_target,
            can_read.is_some(),
            // Search uses arrival order to select candidates. Grep orders its
            // scan by path and can safely discover shallow files first.
            order == GrepScanOrder::Path,
        );
        &walked
    };
    let mut progress = walk.progress.clone();
    for (path, single_name, _) in &walk.files {
        // The shared walk ran before document paths were removed from the
        // text filters. Keep those names out of the scan, not off disk.
        if document_walk.is_some() && !filters.matches(filter_root, path) {
            progress.counts.eligible -= 1;
            progress.counts.filtered += 1;
            continue;
        }
        if stop_scan.load(Ordering::Relaxed)
            || (can_read.is_some() && scan_deadline.passed())
            || can_read.is_some_and(|check| !check(path, *single_name))
        {
            continue;
        }
        if order == GrepScanOrder::Path {
            ordered.push(path.clone());
            continue;
        }
        batch.push(path.clone());
        if batch.len() >= 256 {
            flush_batch(&mut batch, &mut matches);
        }
    }
    flush_batch(&mut batch, &mut matches);
    // A path-ordered scan searches the walked files sorted by path, in
    // batches, in parallel within a batch, and stops after the batch that
    // brings the kept lines to the cap. Each file keeps at most its share of
    // the batch's row budget and never more than the lines still missing
    // when its batch starts (a file the cap needs more lines from is searched
    // again on its own); rows are added in batch order, so the kept lines are
    // the first by path and line whatever order files finish in. Only a scan
    // stopped by its deadline, cancelled, or cut short by the walk's file
    // limit can keep different lines.
    ordered.sort();
    let batches = ordered.chunks(crate::search_index::PATH_ORDER_BATCH_FILES);
    let batch_count = batches.len();
    for (batch_index, batch) in batches.enumerate() {
        if scan_deadline.passed()
            || job_cancellation
                .as_ref()
                .is_some_and(|token| token.cancel_requested_before_commit())
        {
            engine_capped.store(true, Ordering::Relaxed);
            break;
        }
        let remaining = max_results.saturating_sub(matches.len());
        let allowance = crate::search_index::path_order_file_allowance(
            remaining,
            batch.len(),
            crate::search_index::PATH_ORDER_BATCH_ROW_BUDGET,
        );
        let search_one = |file: &PathBuf| {
            let file_matches = AtomicUsize::new(0);
            let file_truncated = AtomicBool::new(false);
            let rows = fallback_search_file(
                file,
                pattern,
                allowance,
                allowance,
                &file_matches,
                &files_searched,
                &files_with_matches,
                &file_truncated,
                &engine_capped,
                job_cancellation.as_ref(),
                &scan_deadline,
                false,
                order.kept_text(),
                Some(&held_kinds),
                false,
            );
            total_matches.fetch_add(file_matches.load(Ordering::Relaxed), Ordering::Relaxed);
            (rows, file_truncated.load(Ordering::Relaxed))
        };
        let per_file: Vec<(Vec<GrepMatch>, bool)> = match path_batch_order_for_test(search_root) {
            Some(reversed) => {
                // Tests finish the batch's files one at a time, forward or
                // reversed, to show the kept lines do not depend on it.
                let mut slots: Vec<(Vec<GrepMatch>, bool)> =
                    (0..batch.len()).map(|_| (Vec::new(), false)).collect();
                let mut positions: Vec<usize> = (0..batch.len()).collect();
                if reversed {
                    positions.reverse();
                }
                for position in positions {
                    slots[position] = search_one(&batch[position]);
                }
                slots
            }
            None => batch
                .par_iter()
                .map_init(
                    || {
                        (
                            crate::bounded_io::enter(io_budget.clone()),
                            alloc_label.enter(),
                        )
                    },
                    |_scope, file| {
                        crate::data_layer::read_fence::inherit(confinement.clone(), || {
                            search_one(file)
                        })
                    },
                )
                .collect(),
        };
        let search_again = |file: usize, need: usize| {
            // The file was already counted as searched (and as matching) by
            // the batch; only its match count changes.
            let file_matches = AtomicUsize::new(0);
            let file_truncated = AtomicBool::new(false);
            let rows = fallback_search_file(
                &batch[file],
                pattern,
                need,
                need,
                &file_matches,
                &AtomicUsize::new(0),
                &AtomicUsize::new(0),
                &file_truncated,
                &engine_capped,
                job_cancellation.as_ref(),
                &scan_deadline,
                false,
                order.kept_text(),
                None,
                false,
            );
            // The batch counted `allowance + 1` matches for it.
            total_matches.fetch_add(
                file_matches
                    .load(Ordering::Relaxed)
                    .saturating_sub(allowance + 1),
                Ordering::Relaxed,
            );
            (rows, file_truncated.load(Ordering::Relaxed))
        };
        let lines_past = crate::search_index::keep_path_ordered_batch(
            &mut matches,
            max_results,
            allowance,
            per_file,
            search_again,
            |rows| crate::search_index::note_path_order_held_rows(search_root, rows),
        );
        if lines_past {
            truncated.store(true, Ordering::Relaxed);
        }
        if matches.len() >= max_results {
            if batch_index + 1 < batch_count {
                // Later files were not read.
                truncated.store(true, Ordering::Relaxed);
                engine_capped.store(true, Ordering::Relaxed);
            }
            break;
        }
    }
    *counts = progress.counts;
    let mut walk_bound = progress.bound;
    if scan_deadline.passed() {
        // Files handed to the search after the deadline were skipped, so the
        // walk is incomplete even when its own loop finished.
        walk_bound = walk_bound.or(Some(WalkBound::TimeBudget));
        engine_capped.store(true, Ordering::Relaxed);
    }

    sort_grep_matches_by_mtime_desc(&mut matches, project_root);
    let files_searched = files_searched.load(Ordering::Relaxed);

    let mut result = GrepResult {
        index_sources_unavailable: false,
        index_read_gaps: progress.error.into_iter().collect(),
        total_matches: total_matches.load(Ordering::Relaxed),
        matches,
        files_searched,
        files_with_matches: files_with_matches.load(Ordering::Relaxed),
        index_status,
        truncated: truncated.load(Ordering::Relaxed),
        fully_degraded: true,
        engine_capped: engine_capped.load(Ordering::Relaxed),
        walk_truncated: walk_bound.is_some(),
        skipped_foreign_mounts: progress.skipped_foreign_mounts,
        missing_on_disk: 0,
        // The walk's own time budget is reported through `walk_truncated`.
        scan_deadline_reached: false,
        files_read_directly: files_searched,
        walk_bound,
        file_kinds: held_kinds.into_kinds(),
    };
    preserve_walk_at_read_deadline(&mut result, scan_deadline.read_any());
    result
}

fn fallback_search_file(
    file: &PathBuf,
    pattern: &CompiledPattern,
    max_results: usize,
    stop_after: usize,
    total_matches: &AtomicUsize,
    files_searched: &AtomicUsize,
    files_with_matches: &AtomicUsize,
    truncated: &AtomicBool,
    engine_capped: &AtomicBool,
    job_cancellation: Option<&crate::executor::JobCancellation>,
    deadline: &GrepScanDeadline,
    authorized_task_artifact: bool,
    kept_text: crate::large_read::MatchTextKept,
    held_kinds: Option<&crate::file_kind::HeldKinds>,
    named: bool,
) -> Vec<GrepMatch> {
    if deadline.passed()
        || should_stop_fallback_search(truncated, total_matches, stop_after, job_cancellation)
    {
        engine_capped.store(true, Ordering::Relaxed);
        return Vec::new();
    }

    let open = if named {
        crate::search_index::open_named_grep_file
    } else {
        crate::search_index::open_grep_file
    };
    let opened = match open(
        file,
        deadline.read_at,
        authorized_task_artifact,
        crate::large_read::Site::GrepFallback,
        || fallback_line_matcher(pattern).is_some(),
    ) {
        Ok(opened) => opened,
        Err(error) => {
            if crate::search_index::is_binary_grep_input(&error) {
                deadline.mark_read();
            }
            if error.kind() == std::io::ErrorKind::TimedOut {
                deadline.mark_reached();
                engine_capped.store(true, Ordering::Relaxed);
            }
            if aft_base::cloud_files::is_cloud_only_error(&error) {
                aft_base::cloud_files::note_omission(file);
            } else if !crate::large_read::is_ceiling_error(&error)
                && !crate::search_index::is_binary_grep_input(&error)
            {
                crate::bounded_io::note_skipped_file(file, &error.to_string());
            }
            return Vec::new();
        }
    };
    deadline.mark_read();
    let bytes = match opened {
        crate::search_index::GrepFileRead::Whole(bytes) => bytes,
        crate::search_index::GrepFileRead::Large(large) => {
            return fallback_search_file_streamed(
                file,
                pattern,
                large,
                max_results,
                stop_after,
                total_matches,
                files_searched,
                files_with_matches,
                truncated,
                engine_capped,
                job_cancellation,
                deadline,
                kept_text,
            );
        }
    };
    crate::large_read::record_whole(crate::large_read::Site::GrepFallback, bytes.len());
    if crate::zero_gaps::binary(&bytes) {
        return Vec::new();
    }
    let content = bytes;
    files_searched.fetch_add(1, Ordering::Relaxed);

    let mut state = FallbackScan {
        kept_text,
        ..FallbackScan::default()
    };
    let mut lines = crate::large_read::WholeLines::fallback(&content);
    let visit = |start, end| {
        !matches!(
            state.visit(
                &mut lines,
                file,
                start,
                end,
                max_results,
                stop_after,
                total_matches,
                truncated,
                engine_capped,
                job_cancellation,
                deadline,
            ),
            MatchVisit::Stop
        )
    };
    let stop = || {
        let stop = deadline.passed()
            || should_stop_fallback_search(truncated, total_matches, stop_after, job_cancellation);
        if stop {
            engine_capped.store(true, Ordering::Relaxed);
        }
        stop
    };
    match pattern {
        CompiledPattern::Literal(literal) => {
            literal.for_each_text_match(
                &content,
                crate::zero_gaps::match_gap_min(&content),
                stop,
                visit,
            );
        }
        CompiledPattern::Regex { compiled, .. } => {
            compiled.for_each_text_match(
                &content,
                crate::zero_gaps::match_gap_min(&content),
                stop,
                visit,
            );
        }
    }
    if let Some(kinds) = held_kinds.filter(|_| state.matched_this_file) {
        kinds.note(file, &content);
    }
    state.finish(files_with_matches)
}

/// The matcher a streamed folder-walk scan may run, when the pattern is
/// line-local; `None` keeps the whole read.
fn fallback_line_matcher(pattern: &CompiledPattern) -> Option<crate::large_read::LineMatcher<'_>> {
    match pattern {
        CompiledPattern::Literal(literal) => crate::large_read::literal_is_line_local(
            &literal.needle,
        )
        .then_some(crate::large_read::LineMatcher::Literal {
            needle: &literal.needle,
            case_insensitive_ascii: literal.case_insensitive_ascii,
        }),
        CompiledPattern::Regex { compiled, .. } => crate::large_read::regex_is_line_local(compiled)
            .then_some(crate::large_read::LineMatcher::Regex(compiled)),
    }
}

/// One file's scan state in [`fallback_search_file`], shared by the
/// whole-buffer scan and the replay of a streamed scan.
#[derive(Default)]
struct FallbackScan {
    kept_text: crate::large_read::MatchTextKept,
    // Start of the line after the last reported one. Grep reports one match
    // per line; once a line is recorded, a literal resumes at the next line
    // start, while a regex engine still decides where its next
    // non-overlapping match starts.
    reported_line_end: usize,
    matched_this_file: bool,
    matches: Vec<GrepMatch>,
}

impl FallbackScan {
    #[allow(clippy::too_many_arguments)]
    fn visit(
        &mut self,
        lines: &mut dyn ScanLines,
        file: &Path,
        match_start: usize,
        match_end: usize,
        max_results: usize,
        stop_after: usize,
        total_matches: &AtomicUsize,
        truncated: &AtomicBool,
        engine_capped: &AtomicBool,
        job_cancellation: Option<&crate::executor::JobCancellation>,
        deadline: &GrepScanDeadline,
    ) -> MatchVisit {
        if deadline.passed()
            || should_stop_fallback_search(truncated, total_matches, stop_after, job_cancellation)
        {
            engine_capped.store(true, Ordering::Relaxed);
            return MatchVisit::Stop;
        }
        if match_start < self.reported_line_end {
            return MatchVisit::SameLine;
        }
        let (line, column, line_text, next_line_start) = lines.line_details(match_start);
        self.reported_line_end = next_line_start;

        self.matched_this_file = true;
        let match_number = total_matches.fetch_add(1, Ordering::Relaxed) + 1;
        if match_number > max_results {
            truncated.store(true, Ordering::Relaxed);
            return MatchVisit::Stop;
        }

        let (match_text, match_full_bytes) =
            lines.kept_match(match_start, match_end, self.kept_text);
        self.matches.push(GrepMatch {
            file: file.to_path_buf(),
            line,
            column,
            line_text,
            match_text,
            match_full_bytes,
            place: None,
        });
        MatchVisit::Recorded { next_line_start }
    }

    fn finish(self, files_with_matches: &AtomicUsize) -> Vec<GrepMatch> {
        if self.matched_this_file {
            files_with_matches.fetch_add(1, Ordering::Relaxed);
        }
        self.matches
    }
}

/// One line-first occurrence a streamed folder-walk scan found, with what
/// [`FallbackScan::visit`] needs from it once the whole file's UTF-8
/// validity, which decides its column, is known.
struct HeldMatch {
    /// Occurrences on the line before this one that the scan skipped as
    /// same-line repeats; each still meets the stop checks on replay.
    same_line_before: usize,
    start: usize,
    line: u32,
    /// The column counted from the matched byte, used when the file is not
    /// valid UTF-8.
    column: u32,
    /// The column counted from the start of the character holding the
    /// matched byte, used when the file is valid UTF-8.
    char_column: u32,
    line_text: String,
    match_text: String,
    match_full_bytes: Option<usize>,
    next_line_start: usize,
}

/// [`ScanLines`] for replaying held occurrences: it answers with the held
/// occurrence's line and text.
struct HeldLines<'a> {
    held: Option<&'a HeldMatch>,
    valid_utf8: bool,
}

impl ScanLines for HeldLines<'_> {
    fn line_details(&mut self, _offset: usize) -> (u32, u32, String, usize) {
        let held = self
            .held
            .expect("a same-line repeat never asks for its line");
        let column = if self.valid_utf8 {
            held.char_column
        } else {
            held.column
        };
        (
            held.line,
            column,
            held.line_text.clone(),
            held.next_line_start,
        )
    }

    fn match_text(&self, _start: usize, _end: usize) -> String {
        self.held
            .expect("a same-line repeat never asks for its text")
            .match_text
            .clone()
    }

    /// The scan that held the occurrence kept no more than it was asked to.
    fn kept_match(
        &self,
        start: usize,
        end: usize,
        _kept: crate::large_read::MatchTextKept,
    ) -> (String, Option<usize>) {
        let full_bytes = self.held.and_then(|held| held.match_full_bytes);
        (self.match_text(start, end), full_bytes)
    }
}

/// [`fallback_search_file`] for a large file and a line-local pattern, read
/// in steps. A match's column depends on whether the whole file is valid
/// UTF-8, so the occurrences are held until the end of the file and then
/// replayed, in order, through the same per-match logic the whole-buffer scan
/// runs. At most `max_results + 1` line-first occurrences are held: the
/// per-match logic always stops by then. A deadline, cancellation or read
/// failure before the end of the file leaves the file without rows and not
/// counted as searched, as a whole read that failed does; a timeout or
/// cancellation also flags the scan capped, as the whole read's timeout
/// does. The same rule holds at the indexed grep sites.
#[allow(clippy::too_many_arguments)]
fn fallback_search_file_streamed(
    file: &Path,
    pattern: &CompiledPattern,
    mut large: crate::search_index::LargeGrepFile,
    max_results: usize,
    stop_after: usize,
    total_matches: &AtomicUsize,
    files_searched: &AtomicUsize,
    files_with_matches: &AtomicUsize,
    truncated: &AtomicBool,
    engine_capped: &AtomicBool,
    job_cancellation: Option<&crate::executor::JobCancellation>,
    deadline: &GrepScanDeadline,
    kept_text: crate::large_read::MatchTextKept,
) -> Vec<GrepMatch> {
    let Some(matcher) = fallback_line_matcher(pattern) else {
        return Vec::new();
    };
    let size = large.reader.size_at_open();
    let mut read = 0u64;
    let mut gaps = crate::zero_gaps::Check::new(&large.head);
    let mut held: Vec<HeldMatch> = Vec::new();
    let mut same_line = 0usize;
    let mut reported_line_end = 0usize;
    let scan = crate::large_read::scan_lines(
        crate::large_read::Site::GrepFallback,
        file,
        &mut large.reader,
        size,
        std::mem::take(&mut large.head),
        &matcher,
        true,
        |bytes| {
            read += bytes.len() as u64;
            gaps.push(bytes, |_| {});
            if gaps.binary(false) {
                return Some(crate::large_read::ScanEnd::Stopped);
            }
            if deadline.passed() {
                return Some(crate::large_read::ScanEnd::Interrupted(
                    crate::large_read::Interrupted::Deadline,
                ));
            }
            crate::search_index::cancelled(job_cancellation)
                .map(crate::large_read::ScanEnd::Interrupted)
        },
        |lines, start, end| {
            if held.len() > max_results {
                return MatchVisit::Stop;
            }
            if start < reported_line_end {
                same_line += 1;
                return MatchVisit::SameLine;
            }
            let (line, column, line_text, next_line_start) = lines.line_details(start);
            let char_column = lines.floor_column(start);
            reported_line_end = next_line_start;
            let (match_text, match_full_bytes) = lines.kept_match(start, end, kept_text);
            held.push(HeldMatch {
                same_line_before: std::mem::take(&mut same_line),
                start,
                line,
                column,
                char_column,
                line_text,
                match_text,
                match_full_bytes,
                next_line_start,
            });
            MatchVisit::Recorded { next_line_start }
        },
    );
    // The scan stops once it holds more occurrences than the replay can
    // use. The rest of the file still decides every column, so it is read
    // for its UTF-8 validity alone, and the scan then counts as finished
    // unless that read was interrupted.
    let scan = match scan {
        Ok(crate::large_read::ScanEnd::Stopped) => {
            let remaining = size.saturating_sub(read);
            validate_rest(
                &mut large.reader,
                remaining,
                &mut gaps,
                deadline.read_at,
                job_cancellation,
                &mut read,
            )
            .map(|rest| {
                rest.map_or(crate::large_read::ScanEnd::Finished, |interrupted| {
                    crate::large_read::ScanEnd::Interrupted(interrupted)
                })
            })
        }
        other => other,
    };
    // Counted once every byte this file needed was read.
    crate::large_read::record(crate::large_read::Site::GrepFallback, size, read);
    match scan {
        Ok(crate::large_read::ScanEnd::Finished) if deadline.passed() => {
            engine_capped.store(true, Ordering::Relaxed);
            return Vec::new();
        }
        Ok(crate::large_read::ScanEnd::Finished | crate::large_read::ScanEnd::Stopped) => {}
        Ok(crate::large_read::ScanEnd::Interrupted(reason)) => {
            if reason == crate::large_read::Interrupted::Deadline {
                deadline.mark_reached();
            }
            engine_capped.store(true, Ordering::Relaxed);
            return Vec::new();
        }
        Err(error) if crate::large_read::is_ceiling_error(&error) => {}
        Err(error) => {
            if error.kind() == std::io::ErrorKind::TimedOut {
                deadline.mark_reached();
                engine_capped.store(true, Ordering::Relaxed);
            }
            crate::bounded_io::note_skipped_file(file, &error.to_string());
            return Vec::new();
        }
    }
    if gaps.binary(true) {
        return Vec::new();
    }
    let valid_utf8 = gaps.valid_utf8(true);
    // Counted where a whole read counts it: after the read, before the scan.
    files_searched.fetch_add(1, Ordering::Relaxed);

    let mut state = FallbackScan {
        kept_text,
        ..FallbackScan::default()
    };
    let mut previous_start = 0usize;
    let mut visit = |held: Option<&HeldMatch>, start: usize| {
        let mut lines = HeldLines { held, valid_utf8 };
        state.visit(
            &mut lines,
            file,
            start,
            start,
            max_results,
            stop_after,
            total_matches,
            truncated,
            engine_capped,
            job_cancellation,
            deadline,
        )
    };
    // The whole-buffer scan ends at the first occurrence its per-match logic
    // stops at; nothing after it is visited.
    let mut stopped = false;
    'replay: for occurrence in &held {
        // A same-line repeat lies on the line recorded last, so its offset is
        // below that line's end, as the recorded occurrence's own offset is.
        for _ in 0..occurrence.same_line_before {
            if matches!(visit(None, previous_start), MatchVisit::Stop) {
                stopped = true;
                break 'replay;
            }
        }
        if matches!(visit(Some(occurrence), occurrence.start), MatchVisit::Stop) {
            stopped = true;
            break;
        }
        previous_start = occurrence.start;
    }
    // The repeats on the last recorded line, which the scan saw after it.
    // Holding more occurrences than `max_results` always ends the replay
    // with a stop (the last one counts past the cap), so this runs only when
    // the scan saw every occurrence.
    if !stopped {
        for _ in 0..same_line {
            if matches!(visit(None, previous_start), MatchVisit::Stop) {
                break;
            }
        }
    }
    state.finish(files_with_matches)
}

/// Read the rest of a streamed file, `remaining` bytes up to its size at
/// open, to validate the text and all zero runs before publishing rows.
/// Stops early for a known binary. `Some` when interrupted. Adds
/// the bytes it reads to `read`.
pub(crate) fn validate_rest(
    reader: &mut crate::bounded_io::Reader,
    remaining: u64,
    gaps: &mut crate::zero_gaps::Check,
    deadline: Option<Instant>,
    job_cancellation: Option<&crate::executor::JobCancellation>,
    read: &mut u64,
) -> std::io::Result<Option<crate::large_read::Interrupted>> {
    let mut steps = crate::large_read::Steps::new(reader, remaining);
    let mut step = Vec::new();
    while !gaps.binary(false) {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Ok(Some(crate::large_read::Interrupted::Deadline));
        }
        if let Some(interrupted) = crate::search_index::cancelled(job_cancellation) {
            return Ok(Some(interrupted));
        }
        step.clear();
        let count = steps.append(&mut step)?;
        *read += count as u64;
        if count == 0 {
            break;
        }
        gaps.push(&step, |_| {});
    }
    Ok(None)
}

fn should_stop_fallback_search(
    truncated: &AtomicBool,
    total_matches: &AtomicUsize,
    stop_after: usize,
    job_cancellation: Option<&crate::executor::JobCancellation>,
) -> bool {
    job_cancellation.is_some_and(|token| token.cancel_requested_before_commit())
        || (truncated.load(Ordering::Relaxed)
            && total_matches.load(Ordering::Relaxed) >= stop_after)
}

#[doc(hidden)]
pub fn parse_path_glob_list<'a>(
    lists: impl IntoIterator<Item = &'a str>,
) -> Result<(Vec<String>, Vec<String>), String> {
    let mut includes = Vec::new();
    let mut excludes = Vec::new();
    for entry in lists.into_iter().flat_map(split_brace_aware) {
        if let Some(exclusion) = entry.strip_prefix('!') {
            if exclusion.is_empty() {
                return Err("missing glob after '!'".to_string());
            }
            excludes.push(exclusion.to_owned());
        } else {
            includes.push(entry);
        }
    }
    Ok((includes, excludes))
}

/// Split a glob list at commas outside brace alternations and character classes.
#[doc(hidden)]
pub fn split_brace_aware(raw: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0;
    let mut depth = 0usize;
    let mut chars = raw.char_indices().peekable();
    while let Some((index, ch)) = chars.next() {
        match ch {
            '\\' if !std::path::is_separator('\\') => {
                let _ = chars.next();
            }
            '[' => {
                let _ = chars.next_if(|(_, ch)| matches!(*ch, '!' | '^'));
                // A closing bracket is literal at the start of a class.
                let _ = chars.next_if(|(_, ch)| *ch == ']');
                for (_, ch) in chars.by_ref() {
                    if ch == ']' {
                        break;
                    }
                }
            }
            '{' => depth += 1,
            '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let entry = raw[start..index].trim();
                if !entry.is_empty() {
                    out.push(entry.to_owned());
                }
                start = index + 1;
            }
            _ => {}
        }
    }
    let tail = raw[start..].trim();
    if !tail.is_empty() {
        out.push(tail.to_owned());
    }
    out
}

#[doc(hidden)]
pub fn glob_path_filters(pattern: &str) -> Result<(Vec<String>, PathFilters), String> {
    let (mut includes, excludes) = parse_path_glob_list([pattern])?;
    if includes.is_empty() && excludes.is_empty() {
        // A blank glob was a literal pattern, not an unrestricted request.
        includes.push(pattern.to_owned());
    }
    let filters = build_path_filters(&includes, &excludes)?;
    Ok((includes, filters))
}

#[doc(hidden)]
pub fn ripgrep_glob(
    search_root: &Path,
    pattern: &str,
    max_results: usize,
) -> Option<FallbackWalkOutcome> {
    let (includes, filters) = glob_path_filters(pattern).ok()?;
    let names_first = !crate::data_layer::read_fence::active()
        && includes.iter().any(|include| !include.is_empty());
    let mut outcome = bounded_fallback_walk_files_with_limits_target(
        if names_first {
            WalkPaths::NamesFirst(search_root)
        } else {
            WalkPaths::Matches(search_root)
        },
        search_root,
        &filters,
        fallback_walk_limit(),
        fallback_walk_budget(),
        false,
        false,
        true,
        "index_unavailable",
        "glob",
    );
    outcome.files.truncate(max_results);
    Some(outcome)
}

pub fn line_starts(content: &str) -> Vec<usize> {
    let mut starts = vec![0usize];
    for (index, byte) in content.bytes().enumerate() {
        if byte == b'\n' {
            starts.push(index + 1);
        }
    }
    starts
}

/// Floor a byte index to the nearest valid `str` char boundary (never panics).
pub fn floor_char_boundary_str(content: &str, mut index: usize) -> usize {
    index = index.min(content.len());
    while index > 0 && !content.is_char_boundary(index) {
        index -= 1;
    }
    index
}

/// Prefix of `content` with at most `max_bytes` UTF-8 bytes, truncated on a char boundary.
pub fn truncate_at_char_boundary(content: &str, max_bytes: usize) -> &str {
    let end = floor_char_boundary_str(content, max_bytes);
    &content[..end]
}

/// Line number, 1-based character column and printable text of the line
/// holding `offset`. The text is bounded the way grep prints it, see
/// [`crate::search_index::bounded_grep_line_text`].
pub fn line_details(content: &str, line_starts: &[usize], offset: usize) -> (u32, u32, String) {
    let (line, column, line_text, _) = line_details_with_next(content, line_starts, offset);
    (line, column, line_text)
}

/// [`line_details`] plus the byte offset where the next line starts (the end
/// of `content` for the last line).
fn line_details_with_next(
    content: &str,
    line_starts: &[usize],
    offset: usize,
) -> (u32, u32, String, usize) {
    let offset = floor_char_boundary_str(content, offset);
    let line_index = match line_starts.binary_search(&offset) {
        Ok(index) => index,
        Err(index) => index.saturating_sub(1),
    };
    let line_start = line_starts.get(line_index).copied().unwrap_or(0);
    // Every entry after the first in `line_starts` follows a newline, so the
    // next entry, when there is one, is one byte past this line's newline.
    let (line_end, next_line_start) = match line_starts.get(line_index + 1) {
        Some(&next) => (next - 1, next),
        None => (content.len(), content.len()),
    };
    let line_text = crate::search_index::bounded_grep_line_text(
        content[line_start..line_end].trim_end_matches('\r'),
    );
    let column = content[line_start..offset].chars().count() as u32 + 1;
    (line_index as u32 + 1, column, line_text, next_line_start)
}

#[cfg(any(test, feature = "test-support"))]
#[doc(hidden)]
pub mod grep_test_fixture;
#[cfg(test)]
use grep_test_fixture::literal;

#[cfg(test)]
mod tests {
    #[test]
    fn observability_fallback_walk_logs_entry_point_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a.rs"), "hello").unwrap();
        let filters = PathFilters::default();
        let (_, lines) = crate::logging::capture_log_lines(|| {
            bounded_fallback_walk_files(dir.path(), dir.path(), &filters, "grep");
            bounded_glob_walk_in_named_ignored_folder(dir.path(), dir.path(), &filters, None);
        });
        let lines: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("fallback walk:"))
            .collect();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(
            lines[0].contains("INFO fallback walk: reason=index_unavailable"),
            "{:?}",
            lines[0]
        );
        assert!(
            lines[1].contains("INFO fallback walk: reason=named_ignored"),
            "{:?}",
            lines[1]
        );
        for line in &lines {
            assert!(line.contains("entries_visited=2"), "{line}");
            assert!(line.contains("files_kept=1"), "{line}");
            assert!(
                line.contains("entry_limit=false time_budget=false count=1"),
                "{line}"
            );
            assert!(line.contains(&format!("root={:?}", dir.path())), "{line}");
        }
        assert!(lines[1].contains("tool=glob"));
    }

    #[test]
    fn walk_deadline_keeps_every_path_already_found() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["a.rs", "b.rs"] {
            std::fs::write(dir.path().join(name), "needle\n").unwrap();
        }
        // The sort hook triggers the deadline after the walk publishes its paths.
        // The wall-clock cap only bounds a hung filesystem helper.
        let watchdog = Duration::from_secs(60);
        let budget = crate::bounded_io::Budget::after(watchdog).with_access_budget(watchdog);
        let response = crate::bounded_io::with_budget(Some(budget), || {
            WALK_DEADLINE_AT_SORT.set(true);
            let walked = bounded_fallback_walk_files_with_limits(
                dir.path(),
                dir.path(),
                &PathFilters::default(),
                10,
                watchdog,
            );
            assert!(walked.walk_truncated);
            assert!(walked.walk_time_limit_reached);
            assert_eq!(walked.entries_visited, 3);
            crate::bounded_io::finish_response(Response::success(
                "walk-deadline",
                serde_json::json!({"complete": true, "files": walked.files, "entries_examined": walked.entries_visited}),
            ))
        });
        assert!(response.success, "{:?}", response.data);
        assert_eq!(response.data["complete"], false);
        assert_eq!(response.data["entries_examined"], 3);
        assert_eq!(
            response.data["gaps"],
            serde_json::json!([
                "Directory walk reached its time budget; only examined entries are reported."
            ])
        );
        assert!(response.data["text"].as_str().unwrap().lines().any(|line| {
            line == "Directory walk reached its time budget; only examined entries are reported."
        }));
        let mut names = response.data["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| {
                Path::new(p.as_str().unwrap())
                    .file_name()
                    .unwrap()
                    .to_str()
                    .unwrap()
            })
            .collect::<Vec<_>>();
        names.sort();
        assert_eq!(
            names,
            ["a.rs", "b.rs"],
            "a late sort must not discard the walk: {:?}",
            response.data
        );
    }

    #[test]
    fn progressing_walk_is_not_a_stalled_access() {
        let dir = tempfile::tempdir().unwrap();
        // 150 entries at 60 ms each need at least 9 s, so the 6 s walk budget
        // always runs out before the walk finishes, on any runner.
        for index in 0..150 {
            std::fs::write(dir.path().join(format!("{index}.rs")), "needle\n").unwrap();
        }
        // Each entry takes 60 ms and one access may take 3 s. A walk that
        // charged its steady progress to one access would stop on that cap
        // after 3 s, before its own 6 s walk budget, so it ends with
        // walk_time_limit_reached false. A correct walk ends on the 6 s walk
        // budget. The access budget stays far above one entry's real time:
        // at 300 ms a single entry on a loaded macOS runner exceeded it, and
        // at 1 s a single file access on a loaded Windows runner (antivirus
        // scanning the freshly written file) did. Either was rightly reported
        // as a stalled access, and neither is what this test is about.
        let budget = crate::bounded_io::Budget::after(Duration::from_secs(12))
            .with_access_budget(Duration::from_secs(3));
        let response = crate::bounded_io::with_budget(Some(budget), || {
            let walked = with_fallback_walk_entry_delay_for_test(Duration::from_millis(60), || {
                bounded_fallback_walk_files_with_limits(
                    dir.path(),
                    dir.path(),
                    &PathFilters::default(),
                    200,
                    Duration::from_secs(6),
                )
            });
            assert!(
                walked.walk_time_limit_reached,
                "walk stopped at one access cap instead of its own time budget: {walked:?}"
            );
            assert!(
                !walked.files.is_empty(),
                "walk reported no files: {walked:?}"
            );
            crate::bounded_io::finish_response(Response::success(
                "progressing-walk",
                serde_json::json!({"complete": false}),
            ))
        });
        assert!(response.success, "{:?}", response.data);
        assert_eq!(response.data["complete"], false);
        assert!(!response.data.to_string().contains("read_blocked"));
    }

    use super::*;
    use crate::pattern_compile::LiteralSearch;

    #[test]
    fn path_pruning_preserves_matches_and_walk_order() {
        // A fixed seed makes a counterexample reproducible without another dependency.
        let mut seed = 0x6cf8_21e9_u32;
        let mut next = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) as usize
        };
        for _ in 0..8 {
            let dir = tempfile::tempdir().unwrap();
            let root = std::fs::canonicalize(dir.path()).unwrap();
            let search = root.join("search");
            let other = root.join("other");
            std::fs::create_dir(&other).unwrap();
            for name in [
                "src/a/top.rs",
                "src/a/generated/script.rs",
                "src/b/tmp/script.rs",
                "src/b/top.rs",
                "src/top.rs",
                "other/top.rs",
            ] {
                let path = search.join(name);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "fixture").unwrap();
            }
            let names = ["src", "src2", "code", "a", "tmp", "generated", "other"];
            for n in 0..28 {
                let mut path = search.clone();
                for _ in 0..=next() % 3 {
                    path.push(names[next() % names.len()]);
                }
                std::fs::create_dir_all(&path).unwrap();
                path.push(format!("file{n}.{}", ["rs", "txt"][next() % 2]));
                std::fs::write(path, "fixture").unwrap();
            }
            #[cfg(unix)]
            {
                // The path matcher treats literal backslashes in names as slashes.
                let path = search.join("src\\a");
                std::fs::create_dir(&path).unwrap();
                std::fs::write(path.join("top.rs"), "fixture").unwrap();
            }
            let absolute = format!("{}/src/a*rs", aft_db::path_filters::to_glob_path(&search));
            // A Windows canonical path may have a verbatim prefix, which the matcher removes.
            let absolute = absolute.strip_prefix("//?/").unwrap_or(&absolute);
            let patterns = [
                "src/a/top.rs",
                "src/a*rs",
                "src*/**/top.rs",
                "**/top.rs",
                "**",
                "src/{a,b}/**",
                "src/?/top.rs",
                "src/[ab]/*.rs",
                "src/[ab,]/*.rs",
                "./src/**",
                "src/a\\*/**",
                "search/src/a*rs",
                "missing/*.rs",
                "!src/a/**",
                "!**/generated/**",
                "!**/tmp/**",
                absolute,
            ];
            for (relative_to, secondary) in [
                (&search, Some(&root)),
                (&other, None),
                (&root, Some(&search)),
                (&search.join("src"), None),
            ] {
                for list in
                    patterns
                        .iter()
                        .map(|pattern| (*pattern).to_string())
                        .chain((0..32).map(|_| {
                            (0..=next() % 3)
                                .map(|_| patterns[next() % patterns.len()])
                                .collect::<Vec<_>>()
                                .join(",")
                        }))
                {
                    let (_, mut filters) = glob_path_filters(&list).unwrap();
                    filters = filters.with_filter_root(relative_to);
                    if let Some(secondary) = secondary {
                        filters = filters.with_secondary_filter_root(secondary);
                    }
                    let paths = |mode| {
                        fallback_target_walk_builder(
                            &search,
                            WalkCoverage::default(),
                            false,
                            false,
                            mode,
                            &filters,
                        )
                        .unwrap()
                        .build()
                        .map(|entry| entry.unwrap())
                        .filter(|entry| {
                            entry.file_type().is_some_and(|kind| kind.is_file())
                                && filters.matches(&search, entry.path())
                        })
                        .map(ignore::DirEntry::into_path)
                        .collect::<Vec<_>>()
                    };
                    assert_eq!(
                        paths(WalkPaths::Matches(&search)),
                        paths(WalkPaths::Unpruned(&search)),
                        "patterns={list:?} root={relative_to:?} other={secondary:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn path_pruning_skips_directory_probe_and_avoids_entry_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let irrelevant = root.join("irrelevant");
        std::fs::create_dir(&irrelevant).unwrap();
        std::fs::create_dir(root.join("wanted")).unwrap();
        let wanted = root.join("wanted/needle.rs");
        std::fs::write(&wanted, "needle").unwrap();
        for n in 0..1_030 {
            std::fs::write(irrelevant.join(format!("f{n}.rs")), "other").unwrap();
        }
        let walk = |pattern| {
            let (_, filters) = glob_path_filters(pattern).unwrap();
            bounded_fallback_walk_files_with_limits(
                &root,
                &root,
                &filters,
                1,
                Duration::from_secs(30),
            )
        };
        assert!(walk("**/wanted/needle.rs").walk_entry_limit_reached);
        #[cfg(unix)]
        let probe = crate::bounded_io::tests::block_directory_probe(&irrelevant, &wanted);
        // The literal prefix and the exact subtree exclusion independently reject the folder.
        for pattern in ["wanted/needle.rs", "**/wanted/needle.rs,!**/irrelevant/**"] {
            let pruned = walk(pattern);
            assert!(!pruned.walk_truncated, "{pruned:?}");
            assert_eq!(pruned.entries_visited, 3);
            assert_eq!(pruned.files, [wanted.clone()]);
        }
        #[cfg(unix)]
        assert_eq!(probe.fired.load(Ordering::Relaxed), 0);
    }

    fn audit10_fallback_matches(bytes: &[u8], pattern: CompiledPattern) -> Vec<GrepMatch> {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("text.txt");
        std::fs::write(&file, bytes).unwrap();
        assert!(!crate::search_index::is_binary_bytes(bytes));
        fallback_search_file(
            &file,
            &pattern,
            10,
            11,
            &AtomicUsize::new(0),
            &AtomicUsize::new(0),
            &AtomicUsize::new(0),
            &AtomicBool::new(false),
            &AtomicBool::new(false),
            None,
            &GrepScanDeadline::at(None, Instant::now),
            false,
            Default::default(),
            None,
            false,
        )
    }

    #[test]
    fn audit10_fallback_literal_accepts_non_utf8_text() {
        let pattern = CompiledPattern::Literal(LiteralSearch {
            needle: b"needle".to_vec(),
            case_insensitive_ascii: false,
        });
        let matches = audit10_fallback_matches(b"caf\xe9 needle\r\nneedle\n", pattern);
        assert_eq!(matches.len(), 2);
        assert_eq!((matches[0].line, matches[0].column), (1, 6));
        assert_eq!(matches[0].line_text, "caf\u{fffd} needle");
        assert_eq!(matches[0].match_text, "needle");
        assert_eq!((matches[1].line, matches[1].column), (2, 1));
    }

    #[test]
    fn audit10_fallback_regex_accepts_non_utf8_text() {
        let crate::pattern_compile::CompileResult::Ok(pattern) = crate::pattern_compile::compile(
            "n[e]+dle",
            crate::pattern_compile::CompileOpts::default(),
        ) else {
            panic!("regex must compile")
        };
        let matches = audit10_fallback_matches(b"caf\xe9 needle\r\nneedle\n", pattern);
        assert_eq!(matches.len(), 2);
        assert_eq!((matches[0].line, matches[0].column), (1, 6));
        assert_eq!(matches[0].line_text, "caf\u{fffd} needle");
        assert_eq!(matches[0].match_text, "needle");
    }

    #[test]
    fn audit10_fallback_builds_line_table_only_on_match() {
        for pattern in ["needle", "n[e]+dle"] {
            let crate::pattern_compile::CompileResult::Ok(pattern) =
                crate::pattern_compile::compile(
                    pattern,
                    crate::pattern_compile::CompileOpts::default(),
                )
            else {
                panic!("pattern must compile")
            };
            crate::search_index::LINE_STARTS_BUILDS.with(|count| count.set(0));
            assert!(audit10_fallback_matches(b"no match\nsecond line\n", pattern).is_empty());
            crate::search_index::LINE_STARTS_BUILDS.with(|count| assert_eq!(count.get(), 0));
        }
    }

    #[test]
    fn audit10_fallback_preserves_utf8_line_rendering() {
        let pattern = CompiledPattern::Literal(LiteralSearch {
            needle: b"needle".to_vec(),
            case_insensitive_ascii: false,
        });
        let matches = audit10_fallback_matches("caf\u{e9} needle\r\r\n".as_bytes(), pattern);
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].line, matches[0].column), (1, 6));
        assert_eq!(matches[0].line_text, "caf\u{e9} needle");
    }

    #[test]
    fn audit10_fallback_byte_regex_preserves_utf8_character_columns() {
        let crate::pattern_compile::CompileResult::Ok(pattern) = crate::pattern_compile::compile(
            r"(?-u:\xA9)",
            crate::pattern_compile::CompileOpts::default(),
        ) else {
            panic!("byte regex must compile")
        };
        let matches = audit10_fallback_matches("caf\u{e9} needle\n".as_bytes(), pattern);
        assert_eq!(matches.len(), 1);
        assert_eq!((matches[0].line, matches[0].column), (1, 4));
        assert_eq!(matches[0].line_text, "caf\u{e9} needle");
        assert_eq!(matches[0].match_text, "\u{fffd}");
    }

    #[test]
    fn audit10_merge_canonicalizes_once_per_raw_file() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("one.rs");
        std::fs::write(&file, "one\ntwo\n").unwrap();
        let mut calls = 0;
        let merged = merge_grep_results_with_canonicalizer(
            vec![
                result(
                    vec![grep_match(&file, 1, 1), grep_match(&file, 2, 1)],
                    false,
                    IndexStatus::Ready,
                ),
                result(vec![grep_match(&file, 1, 1)], false, IndexStatus::Ready),
            ],
            root.path(),
            10,
            |path| {
                calls += 1;
                canonical_key(path)
            },
        );
        assert_eq!(merged.matches.len(), 2);
        assert_eq!(calls, 1);
    }

    #[test]
    fn audit10_merge_duplicate_scopes_do_not_inflate_match_counts() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join("one.rs");
        std::fs::write(&file, "needle\n").unwrap();
        let merged = merge_grep_results(
            vec![
                result(vec![grep_match(&file, 1, 1)], false, IndexStatus::Ready),
                result(vec![grep_match(&file, 1, 1)], false, IndexStatus::Ready),
            ],
            root.path(),
            1,
        );
        assert_eq!(merged.matches.len(), 1);
        assert_eq!(merged.total_matches, 1);
        assert_eq!(merged.files_with_matches, 1);
        assert!(!merged.truncated);
        let mut incomplete = result(vec![grep_match(&file, 1, 1)], true, IndexStatus::Ready);
        incomplete.total_matches = 5;
        let merged = merge_grep_results(
            vec![
                result(vec![grep_match(&file, 1, 1)], false, IndexStatus::Ready),
                incomplete,
            ],
            root.path(),
            10,
        );
        assert_eq!(merged.total_matches, 5);
        assert!(merged.truncated);
    }

    #[cfg(unix)]
    #[test]
    fn grep_scan_deadline_bounds_blocked_file_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blocked.txt");
        std::fs::write(&path, "released\n").unwrap();
        let fifo = dir.path().join("consent-probe");
        crate::bounded_io::tests::fifo(&fifo);
        let probe = crate::bounded_io::tests::block_directory_probe(dir.path(), &fifo);
        let (tx, rx) = std::sync::mpsc::channel();
        let input = path.clone();
        let thread = std::thread::spawn(move || {
            let total = AtomicUsize::new(0);
            let searched = AtomicUsize::new(0);
            let matched = AtomicUsize::new(0);
            let truncated = AtomicBool::new(false);
            let capped = AtomicBool::new(false);
            let matches = fallback_search_file(
                &input,
                &literal("released"),
                100,
                200,
                &total,
                &searched,
                &matched,
                &truncated,
                &capped,
                None,
                &GrepScanDeadline::after(Duration::from_millis(80)),
                false,
                Default::default(),
                None,
                false,
            );
            tx.send((
                matches,
                searched.load(Ordering::Relaxed),
                capped.load(Ordering::Relaxed),
            ))
            .unwrap();
        });
        let before_writer = rx.recv_timeout(Duration::from_millis(800));
        crate::bounded_io::tests::release_fifo(&fifo);
        thread.join().unwrap();
        let (matches, searched, capped) =
            before_writer.expect("grep checked its scan deadline only after open returned");
        assert!(matches.is_empty());
        assert_eq!(
            probe.fired.load(Ordering::Relaxed),
            1,
            "the actual first-access probe must run"
        );
        assert_eq!(searched, 0);
        assert!(
            capped,
            "a blocked file is an incomplete search, not a zero-match answer"
        );
    }

    /// 256 files of 100,000 matching lines each: 25.6 million matching lines,
    /// of which the default store cap of 100,100 keeps the first by path.
    fn dense_lines_project() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let content = "x\n".repeat(100_000);
        for index in 0..256 {
            std::fs::write(root.join(format!("dense_{index:03}.txt")), &content).unwrap();
        }
        (dir, root)
    }

    /// The rows a capped path-ordered grep of [`dense_lines_project`] keeps:
    /// every line of the first file and the first 100 of the second.
    fn dense_lines_first_rows(root: &Path) -> Vec<(PathBuf, u32)> {
        let first = root.join("dense_000.txt");
        let second = root.join("dense_001.txt");
        (1..=100_000)
            .map(|line| (first.clone(), line))
            .chain((1..=100).map(|line| (second.clone(), line)))
            .collect()
    }

    #[test]
    fn path_ordered_fallback_scan_of_dense_files_holds_at_most_its_row_budget() {
        let (_dir, root) = dense_lines_project();
        let max_results = 100_100;
        crate::search_index::path_order_held_rows_for_test::take(&root);
        let result = fallback_grep_with_limits_counted(
            &root,
            &root,
            &root,
            &literal("x"),
            &PathFilters::default(),
            max_results,
            IndexStatus::Fallback,
            None,
            10_000,
            Duration::from_secs(600),
            &mut ScopeFileCounts::default(),
            false,
            GrepScanOrder::Path,
            None,
            None,
        );
        let peak = crate::search_index::path_order_held_rows_for_test::take(&root);
        // Every file of a batch keeping all 100,100 lines the cap needs would
        // hold 25.6 million rows to keep 100,100.
        assert!(
            peak <= max_results + crate::search_index::PATH_ORDER_BATCH_ROW_BUDGET,
            "held {peak} rows at once"
        );
        assert!(result.truncated);
        let mut kept: Vec<(PathBuf, u32)> = result
            .matches
            .iter()
            .map(|row| (row.file.clone(), row.line))
            .collect();
        kept.sort();
        assert_eq!(kept, dense_lines_first_rows(&root));
    }

    fn grep_match(file: &Path, line: u32, column: u32) -> GrepMatch {
        GrepMatch::new(file, line, column, "needle".into(), "needle".into())
    }

    fn result(matches: Vec<GrepMatch>, truncated: bool, status: IndexStatus) -> GrepResult {
        GrepResult {
            index_sources_unavailable: false,
            index_read_gaps: Vec::new(),
            total_matches: matches.len(),
            files_searched: matches.len(),
            files_with_matches: matches.len(),
            matches,
            index_status: status,
            truncated,
            fully_degraded: false,
            engine_capped: false,
            walk_truncated: false,
            skipped_foreign_mounts: 0,
            missing_on_disk: 0,
            scan_deadline_reached: false,
            files_read_directly: 0,
            walk_bound: None,
            file_kinds: HashMap::new(),
        }
    }

    #[test]
    fn optional_path_exclusion_controls_visible_totals_without_affecting_default_grep() {
        fn excludes_tests(path: &Path, root: &Path) -> bool {
            path.strip_prefix(root)
                .is_ok_and(|relative| relative.starts_with("tests"))
        }

        let project = tempfile::tempdir().expect("project");
        let test_file = project.path().join("tests/case.rs");
        let source_file = project.path().join("src/lib.rs");
        std::fs::create_dir_all(test_file.parent().expect("test parent")).expect("test dir");
        std::fs::create_dir_all(source_file.parent().expect("source parent")).expect("source dir");
        std::fs::write(&test_file, "const NEEDLE: &str = \"needle\";\n").expect("test file");
        std::fs::write(&source_file, "pub fn needle() {}\n").expect("source file");
        let pattern = match crate::pattern_compile::compile(
            "needle",
            crate::pattern_compile::CompileOpts {
                literal: true,
                ..crate::pattern_compile::CompileOpts::default()
            },
        ) {
            crate::pattern_compile::CompileResult::Ok(pattern) => pattern,
            other => panic!("compile literal: {other:?}"),
        };

        let filters = PathFilters::default();
        let unfiltered = fallback_grep(
            project.path(),
            project.path(),
            project.path(),
            &pattern,
            &filters,
            10,
            IndexStatus::Fallback,
            None,
        );
        assert_eq!(unfiltered.total_matches, 2);
        assert_eq!(unfiltered.matches.len(), 2);

        let visible = fallback_grep(
            project.path(),
            project.path(),
            project.path(),
            &pattern,
            &filters,
            10,
            IndexStatus::Fallback,
            Some(excludes_tests),
        );
        assert_eq!(visible.total_matches, 1);
        assert_eq!(visible.matches.len(), 1);
        assert_eq!(visible.files_searched, 1);
        assert_eq!(visible.files_with_matches, 1);
        assert_eq!(visible.matches[0].file, source_file);
        assert!(!visible.truncated);
        assert!(!visible.engine_capped);
    }

    #[test]
    fn single_root_uses_requested_max() {
        let scope = GrepScope {
            roots: vec![ResolvedRoot {
                search_root: PathBuf::from("/project"),
                filter_root: PathBuf::from("/project"),
                pattern_project_root: None,
                use_index: true,
                is_external: false,
                ignored_target: false,
                authorized_task_artifact: false,
                held_source: None,
                external_read_request: None,
                document_walk: None,
            }],
            multi_root: false,
            per_root_max: 10,
            explicit_single_file: false,
        };
        assert!(!scope.multi_root);
        assert_eq!(scope.per_root_max, 10);
    }

    #[test]
    fn grep_ignore_disclosure_is_suppressed_while_confined() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), ".agents/\n").unwrap();
        std::fs::create_dir(dir.path().join(".agents")).unwrap();
        let scope = GrepScope {
            roots: vec![ResolvedRoot {
                search_root: dir.path().to_path_buf(),
                filter_root: dir.path().to_path_buf(),
                use_index: false,
                is_external: false,
                ignored_target: false,
                pattern_project_root: None,
                authorized_task_artifact: false,
                held_source: None,
                external_read_request: None,
                document_walk: None,
            }],
            multi_root: false,
            per_root_max: 10,
            explicit_single_file: false,
        };
        assert_eq!(scope_ignored_entries(&scope).unwrap().names, [".agents/"]);
        aft_db::read_fence::with_root("ignore-disclosure", || {
            TARGET_WALK_BUILDERS.with(|count| count.set(0));
            assert!(scope_ignored_entries(&scope).is_none());
            TARGET_WALK_BUILDERS.with(|count| assert_eq!(count.get(), 0));
            Ok(())
        })
        .unwrap();
    }

    fn ignore_probe_answer() -> IgnoredScopeEntries {
        IgnoredScopeEntries {
            names: vec![".agents/".to_string()],
            total: 1,
            truncated: false,
        }
    }

    #[test]
    fn grep_ignore_disclosure_ready_probe_keeps_its_result() {
        let probe = IgnoredScopeProbe::ready(
            Some(ignore_probe_answer()),
            Instant::now() + Duration::from_secs(1),
        );
        assert_eq!(probe.finish().unwrap().names, [".agents/"]);
    }

    #[test]
    fn grep_ignore_disclosure_late_probe_is_cancelled_without_waiting_for_work() {
        let worker = IgnoreProbeWorker::new().unwrap();
        let (entered, started) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (finished, observed) = std::sync::mpsc::channel();
        let probe = worker
            .start(Instant::now() + Duration::from_secs(1), move |cancelled| {
                entered.send(()).unwrap();
                let _ = blocked.recv();
                finished.send(cancelled.load(Ordering::Acquire)).unwrap();
                Some(ignore_probe_answer())
            })
            .unwrap();
        started.recv_timeout(Duration::from_secs(30)).unwrap();
        let before = Instant::now();
        assert!(probe.finish().is_none());
        assert!(before.elapsed() < Duration::from_millis(100));
        release.send(()).unwrap();
        assert!(observed.recv_timeout(Duration::from_secs(30)).unwrap());
    }

    #[test]
    fn grep_ignore_disclosure_busy_worker_does_not_enqueue_or_wait() {
        let worker = IgnoreProbeWorker::new().unwrap();
        let (entered, started) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (finished, observed) = std::sync::mpsc::channel();
        let probe = worker
            .start(Instant::now() + Duration::from_secs(1), move |_| {
                entered.send(()).unwrap();
                let _ = blocked.recv();
                finished.send(()).unwrap();
                None
            })
            .unwrap();
        started.recv_timeout(Duration::from_secs(30)).unwrap();
        let before = Instant::now();
        assert!(worker
            .start(Instant::now() + Duration::from_secs(1), |_| {
                panic!("busy worker must not run another probe")
            })
            .is_none());
        assert!(before.elapsed() < Duration::from_millis(100));
        drop(probe);
        release.send(()).unwrap();
        observed.recv_timeout(Duration::from_secs(30)).unwrap();
    }

    #[test]
    fn grep_ignore_disclosure_cancelled_queued_probe_does_no_work() {
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        let worker = IgnoreProbeWorker {
            sender,
            busy: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        };
        let probe = worker
            .start(Instant::now() + Duration::from_secs(1), |_| {
                panic!("cancelled queued probe must not start filesystem work")
            })
            .unwrap();
        drop(probe);
        receiver.recv().unwrap()();
        assert!(!worker.busy.load(Ordering::Acquire));
    }

    #[test]
    fn multi_root_uses_double_per_root_max() {
        let project = tempfile::tempdir().expect("project");
        struct PathsWithin<'a>(&'a Path);
        impl ReadPolicy for PathsWithin<'_> {
            fn validate_read_path(
                &self,
                request: &str,
                _session: &str,
                path: &Path,
            ) -> Result<PathBuf, Response> {
                if path.starts_with(self.0) {
                    Ok(path.to_path_buf())
                } else {
                    Err(aft_db::read_fence::refusal(request, path))
                }
            }

            fn root_too_broad(&self) -> bool {
                false
            }

            fn is_home_root(&self) -> bool {
                false
            }
        }
        let left = project.path().join("left");
        let right = project.path().join("right");
        std::fs::create_dir_all(&left).expect("left");
        std::fs::create_dir_all(&right).expect("right");
        let paths = serde_json::json!([left.display().to_string(), right.display().to_string()]);

        let scope = resolve_grep_scope_for_root(
            project.path().to_path_buf(),
            Some(&paths),
            10,
            "test",
            "test",
            &PathsWithin(project.path()),
            &|_, _| None,
            &|_| None,
            None,
        )
        .expect("scope");

        assert!(scope.multi_root);
        assert_eq!(scope.per_root_max, 20);
    }

    #[test]
    fn bounded_fallback_walk_truncates_at_file_cap() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        for i in 0..25 {
            let path = root.join(format!("file_{i:03}.txt"));
            std::fs::write(path, "needle\n").expect("write");
        }
        let filters = build_path_filters(&["**/*.txt".to_string()], &[]).expect("filters");
        let outcome = bounded_fallback_walk_files_with_limits(
            root,
            root,
            &filters,
            20,
            Duration::from_secs(60),
        );
        assert!(outcome.walk_truncated);
        assert_eq!(outcome.files.len(), 20);
    }

    #[test]
    fn bounded_fallback_walk_small_tree_not_truncated() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::write(root.join("a.txt"), "x\n").expect("write");
        std::fs::write(root.join("b.txt"), "x\n").expect("write");
        let filters = build_path_filters(&["**/*.txt".to_string()], &[]).expect("filters");
        let outcome = bounded_fallback_walk_files(root, root, &filters, "grep");
        assert!(!outcome.walk_truncated);
        assert_eq!(outcome.files.len(), 2);
    }

    #[test]
    fn path_ordered_fallback_grep_keeps_shallow_files_at_the_file_cap() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let nested = root.join("checkout");
        std::fs::create_dir(&nested).unwrap();
        for i in 0..16 {
            std::fs::write(nested.join(format!("nested-{i}.txt")), "needle\n").unwrap();
        }
        let direct = [root.join("one.txt"), root.join("two.txt")];
        for path in &direct {
            std::fs::write(path, "needle\n").unwrap();
        }
        let mut counts = ScopeFileCounts::default();
        let result = fallback_grep_with_limits_counted(
            root,
            root,
            root,
            &literal("needle"),
            &PathFilters::default(),
            20,
            IndexStatus::Fallback,
            None,
            direct.len(),
            Duration::from_secs(60),
            &mut counts,
            false,
            GrepScanOrder::Path,
            None,
            None,
        );
        assert_eq!(result.walk_bound, Some(WalkBound::FileLimit(direct.len())));
        assert_eq!(result.matches.len(), direct.len());
        assert!(result.matches.iter().all(|row| direct.contains(&row.file)));
    }

    #[test]
    fn outside_glob_counts_nonmatching_names_and_still_admits_matching_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let source = root.join("source");
        std::fs::create_dir(&source).unwrap();
        let wanted = source.join("wanted.rs");
        std::fs::write(&wanted, "source").unwrap();
        std::fs::write(source.join(".DS_Store"), "not project content").unwrap();
        for i in 0..24 {
            std::fs::write(source.join(format!("other-{i}.rs")), "source").unwrap();
        }
        let target = root.join("target");
        std::fs::create_dir(&target).unwrap();
        std::fs::write(target.join("wanted.rs"), "not project content").unwrap();

        let outcome = ripgrep_glob(&root, "**/wanted.rs,**/.DS_Store", 100).unwrap();
        assert_eq!(outcome.files, [wanted]);
        assert_eq!(outcome.entries_visited, 27); // Root, source directory and 25 source names.
        assert!(!outcome.walk_truncated && outcome.error.is_none());
    }

    #[cfg(unix)]
    #[test]
    fn shallow_first_fallback_walk_preserves_complete_results_and_order() {
        use std::time::SystemTime;

        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("scope");
        std::fs::create_dir_all(root.join("nested/deep")).unwrap();
        std::fs::create_dir(dir.path().join("elsewhere")).unwrap();
        std::fs::write(dir.path().join("elsewhere/linked.log"), "not searched").unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), root.join("link")).unwrap();
        for (file, contents) in [
            (".gitignore", "root-skip.log\n"),
            ("nested/.gitignore", "git-skip.log\n"),
            ("nested/deep/.ignore", "ignore-skip.log\n"),
            ("root-skip.log", "ignored"),
            ("nested/git-skip.log", "ignored"),
            ("nested/deep/ignore-skip.log", "ignored"),
            ("nested/excluded.log", "excluded by request"),
        ] {
            std::fs::write(root.join(file), contents).unwrap();
        }
        let expected = [root.join("nested/deep/deep.log"), root.join("direct.log")];
        for (path, seconds) in expected.iter().zip([200, 100]) {
            std::fs::File::create(path)
                .unwrap()
                .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(seconds))
                .unwrap();
        }
        // A slashless wildcard still matches files below subdirectories.
        let filters = build_path_filters(&["*.log".into()], &["**/excluded.log".into()]).unwrap();
        let legacy = bounded_fallback_walk_files_with_limits(
            &root,
            &root,
            &filters,
            fallback_walk_limit(),
            fallback_walk_budget(),
        );
        let shallow = bounded_fallback_walk_files(&root, &root, &filters, "glob");
        assert!(!legacy.walk_truncated && !shallow.walk_truncated);
        assert!(legacy.error.is_none() && shallow.error.is_none());
        assert_eq!(shallow.entries_visited, legacy.entries_visited);
        assert_eq!(shallow.files, legacy.files);
        assert_eq!(shallow.files, expected);
    }

    #[test]
    fn fallback_project_walk_prunes_large_ignored_trees() {
        // build is also a fixed directory skip; vendor makes sure Git's own
        // directory pruning, rather than only that backstop, is exercised.
        for ignored_directory in ["build", "vendor"] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            std::fs::create_dir(root.join(".git")).unwrap();
            std::fs::create_dir(root.join(ignored_directory)).unwrap();
            std::fs::create_dir(root.join("src")).unwrap();
            std::fs::write(root.join(".gitignore"), format!("{ignored_directory}/\n")).unwrap();
            for index in 0..20_000 {
                std::fs::write(
                    root.join(ignored_directory).join(format!("{index}.txt")),
                    "artifact\n",
                )
                .unwrap();
            }
            for index in 0..5 {
                std::fs::write(
                    root.join("src").join(format!("{index}.rs")),
                    "fn needle() {}\n",
                )
                .unwrap();
            }
            let filters = build_path_filters(&["*.rs".to_string()], &[]).unwrap();
            let mut counts = ScopeFileCounts::default();
            let result = fallback_grep_counted(
                root,
                root,
                root,
                &literal("needle"),
                &filters,
                100,
                IndexStatus::Fallback,
                None,
                &mut counts,
                false,
                GrepScanOrder::Arrival,
            );
            assert_eq!(result.total_matches, 5, "{ignored_directory}: {result:?}");
            assert!(!result.walk_truncated, "{ignored_directory}: {result:?}");
            assert!(
                counts.entries_visited < 100,
                "{ignored_directory}: grep visited {} entries",
                counts.entries_visited
            );
            let outcome = bounded_fallback_walk_files(root, root, &filters, "grep");
            assert_eq!(outcome.files.len(), 5);
            assert!(!outcome.walk_truncated, "{ignored_directory}: {outcome:?}");
            assert!(
                outcome.entries_visited < 100,
                "{ignored_directory}: visited {} entries",
                outcome.entries_visited
            );
            let counts = diagnose_scope_counts(root, root, &filters, false).unwrap();
            assert_eq!(
                counts.ignored, 2,
                "the ignored tree and the fixed .git skip"
            );
            assert_eq!(
                counts.examined, 6,
                "five sources and .gitignore, not build artifacts"
            );
            assert!(
                counts.entries_visited < 100,
                "{ignored_directory}: exclusion probe visited {} entries",
                counts.entries_visited
            );
        }
    }

    #[test]
    fn ordinary_fallback_walk_visits_same_entries_as_original_crate_walk() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for directory in [".git", "src", "vendor", "build"] {
            std::fs::create_dir(root.join(directory)).unwrap();
        }
        for (path, content) in [
            (".gitignore", "vendor/\n*.log\n"),
            (".aftignore", "src/private.rs\n"),
            ("src/main.rs", "source\n"),
            ("src/private.rs", "private\n"),
            ("src/trace.log", "trace\n"),
            ("vendor/generated.rs", "generated\n"),
            ("build/output.rs", "output\n"),
            (".hidden.rs", "hidden\n"),
        ] {
            std::fs::write(root.join(path), content).unwrap();
        }
        // Reproduce the pre-change builder independently, including its fixed
        // skips and default require_git setting, rather than comparing two
        // calls through the same implementation.
        let mut original = WalkBuilder::new(root);
        original
            .same_file_system(true)
            .hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .add_custom_ignore_filename(".aftignore")
            .filter_entry(|entry| {
                if entry.file_type().is_some_and(|kind| kind.is_dir()) {
                    return !matches!(
                        entry.file_name().to_str(),
                        Some(
                            "node_modules"
                                | "target"
                                | "venv"
                                | ".venv"
                                | ".git"
                                | "__pycache__"
                                | ".tox"
                                | "dist"
                                | "build"
                        )
                    );
                }
                !crate::os_metadata::is_os_metadata_file_name(entry.file_name())
            });
        let expected = original
            .build()
            .map(|entry| entry.unwrap().into_path())
            .collect::<Vec<_>>();
        let actual =
            fallback_project_walk_builder(root, WalkCoverage::default(), &PathFilters::default())
                .build()
                .map(|entry| entry.unwrap().into_path())
                .collect::<Vec<_>>();
        assert_eq!(actual, expected);
        assert!(actual.contains(&root.join("src/main.rs")));
        assert!(!actual.contains(&root.join("vendor/generated.rs")));
        assert!(!actual.contains(&root.join("src/private.rs")));
        // Outside a Git repository the same .gitignore rules apply, so the
        // walk exposes exactly the file set the repository walk did (#403).
        let in_repository = actual;
        std::fs::remove_dir(root.join(".git")).unwrap();
        let mut actual =
            fallback_project_walk_builder(root, WalkCoverage::default(), &PathFilters::default())
                .build()
                .map(|entry| entry.unwrap().into_path())
                .collect::<Vec<_>>();
        actual.sort();
        let mut without_git_dir = in_repository;
        without_git_dir.sort();
        assert_eq!(actual, without_git_dir);
        assert!(!actual.contains(&root.join("vendor/generated.rs")));
        assert!(!actual.contains(&root.join("src/private.rs")));
    }

    fn fallback_walk_set(root: &Path) -> std::collections::BTreeSet<String> {
        let outcome = bounded_fallback_walk_files(root, root, &PathFilters::default(), "grep");
        assert!(!outcome.walk_truncated, "fixture walk must not truncate");
        crate::data_layer::ignore_rules::ignore_rules_fixture::relative_set(root, &outcome.files)
    }

    #[test]
    fn fallback_walk_honours_gitignore_in_non_git_root_like_git_root() {
        use crate::data_layer::ignore_rules::ignore_rules_fixture as fixture;
        let plain_dir = tempfile::tempdir().unwrap();
        let git_dir = tempfile::tempdir().unwrap();
        fixture::write(plain_dir.path(), false);
        fixture::write(git_dir.path(), true);

        let plain = fallback_walk_set(plain_dir.path());
        fixture::assert_honours_ignore_rules(&plain, "non-git grep/glob fallback walk");
        assert_eq!(plain, fallback_walk_set(git_dir.path()));
    }
    #[test]
    fn target_walk_counts_custom_ignores_and_preserves_rule_precedence() {
        let dir = tempfile::tempdir().unwrap();
        for (name, content) in [
            (".gitignore", "a.log\nb.log\n"),
            (".ignore", "!a.log\n!b.log\n"),
            (".aftignore", "a.log\n"),
            ("a.log", "ignored\n"),
            ("b.log", "visible\n"),
        ] {
            std::fs::write(dir.path().join(name), content).unwrap();
        }
        let filters = build_path_filters(&["*.log".to_string()], &[]).unwrap();
        let outcome = bounded_fallback_walk_files(dir.path(), dir.path(), &filters, "grep");
        assert_eq!(outcome.files, vec![dir.path().join("b.log")]);
        let counts = diagnose_scope_counts(dir.path(), dir.path(), &filters, false).unwrap();
        assert_eq!(counts.examined, 5);
        assert_eq!(counts.ignored, 1);
        assert_eq!(counts.filtered, 3);
        assert_eq!(counts.eligible, 1);
    }

    #[test]
    fn explicit_target_walk_keeps_ancestor_file_rules_and_default_directory_skips() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("reports");
        std::fs::create_dir_all(root.join("nested")).unwrap();
        std::fs::write(
            dir.path().join(".gitignore"),
            "reports/\n*.log\n!keep.log\n",
        )
        .unwrap();
        std::fs::write(root.join("keep.log"), "keep\n").unwrap();
        std::fs::write(root.join("skip.log"), "skip\n").unwrap();
        std::fs::write(root.join("nested/.gitignore"), "!child.log\n").unwrap();
        std::fs::write(root.join("nested/child.log"), "keep nested whitelist\n").unwrap();
        for name in [".git", "node_modules", "target"] {
            // A .git marker at the target itself would start a new repository
            // and legitimately stop inherited Git rules. Test its fixed skip
            // in a descendant instead, without changing the target's identity.
            let skipped = if name == ".git" {
                root.join("default-skips/.git")
            } else {
                root.join(name)
            };
            std::fs::create_dir_all(&skipped).unwrap();
            std::fs::write(skipped.join("keep.log"), "default skip\n").unwrap();
        }
        let filters = build_path_filters(&["*.log".to_string()], &[]).unwrap();
        let outcome = bounded_fallback_walk_files_for_target(&root, &root, &filters, true, "grep");
        assert_eq!(outcome.files.len(), 2, "{:?}", outcome.files);
        assert!(outcome.files.contains(&root.join("keep.log")));
        assert!(outcome.files.contains(&root.join("nested/child.log")));
        let counts = diagnose_scope_counts(&root, &root, &filters, true).unwrap();
        assert_eq!(counts.examined, 4);
        // One ignored file and the three fixed-skip directories, not their files.
        assert_eq!(counts.ignored, 4);
    }

    #[test]
    fn empty_scope_shared_walker_builds_once_per_probe_and_keeps_counts_fresh() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".aftignore"), "skip.log\n").unwrap();
        for index in 0..32 {
            let child = dir.path().join(format!("child-{index}"));
            std::fs::create_dir_all(child.join("nested")).unwrap();
            std::fs::write(child.join("nested/leaf.rs"), "fn leaf() {}\n").unwrap();
            std::fs::create_dir(child.join("target")).unwrap();
            std::fs::write(child.join("target/hidden.rs"), "not examined\n").unwrap();
        }
        let filters = build_path_filters(&["*.nomatch".to_string()], &[]).unwrap();
        let before = TARGET_WALK_BUILDERS.with(std::cell::Cell::get);
        let probe = || {
            diagnose_scope_counts_unbounded(
                dir.path(),
                dir.path(),
                &filters,
                false,
                Instant::now() + Duration::from_secs(30),
            )
            .unwrap()
        };
        let first = probe();
        assert_eq!(TARGET_WALK_BUILDERS.with(std::cell::Cell::get) - before, 1);
        assert_eq!(
            (
                first.examined,
                first.filtered,
                first.eligible,
                first.ignored
            ),
            (33, 33, 0, 32)
        );
        std::fs::write(dir.path().join("skip.log"), "new ignored child\n").unwrap();
        let second = probe();
        assert_eq!(TARGET_WALK_BUILDERS.with(std::cell::Cell::get) - before, 2);
        assert_eq!(
            (
                second.examined,
                second.filtered,
                second.eligible,
                second.ignored
            ),
            (34, 33, 0, 33)
        );
    }

    #[test]
    fn empty_scope_probes_stop_at_an_expired_call_budget() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(".gitignore"), "ignored/\n").unwrap();
        std::fs::create_dir(dir.path().join("ignored")).unwrap();
        std::fs::write(dir.path().join("ignored").join("skip.log"), "ignored\n").unwrap();
        std::fs::write(dir.path().join("a.log"), "visible\n").unwrap();
        std::fs::write(dir.path().join("b.txt"), "other\n").unwrap();
        // A filter matching nothing leaves the scope empty. The probes still
        // break that empty scope down honestly: the ignored directory counts
        // once without opening it, and the three visible files count as
        // filtered. The visit count covers both passes over the root: the
        // ignore-aware walk (the root plus three accepted children) and the
        // directory listing it is compared against.
        let filters = build_path_filters(&["*.nomatch".to_string()], &[]).unwrap();
        let counts = diagnose_scope_counts(dir.path(), dir.path(), &filters, false)
            .expect("a tiny scope fits inside the call budget");
        assert_eq!(counts.examined, 3);
        assert_eq!(counts.ignored, 1);
        assert_eq!(counts.filtered, 3);
        assert_eq!(counts.eligible, 0);
        assert_eq!(counts.entries_visited, 8);
        let scope = GrepScope {
            roots: vec![ResolvedRoot {
                search_root: dir.path().to_path_buf(),
                filter_root: dir.path().to_path_buf(),
                use_index: false,
                is_external: true,
                ignored_target: false,
                pattern_project_root: None,
                authorized_task_artifact: false,
                held_source: None,
                external_read_request: None,
                document_walk: None,
            }],
            multi_root: false,
            per_root_max: 10,
            explicit_single_file: false,
        };
        assert_eq!(scope_has_files(&scope, &filters), Some(false));
        // An expired call budget leaves the breakdown unknown instead of
        // walking: the deadline check runs before the first entry, so neither
        // probe visits anything.
        with_fallback_walk_budget_for_test(Duration::ZERO, || {
            assert!(
                diagnose_scope_counts(dir.path(), dir.path(), &filters, false).is_none(),
                "an expired call budget leaves the breakdown unknown instead of walking"
            );
            assert_eq!(
                scope_has_files(&scope, &filters),
                None,
                "an expired call budget leaves scope presence unknown instead of walking"
            );
        });
    }

    #[test]
    fn filter_root_is_project_for_in_project_and_search_root_for_external_unindexed() {
        let project = PathBuf::from("/project");
        let in_project = compute_filter_root(&project, Path::new("/project/src"), true, false);
        let external = compute_filter_root(&project, Path::new("/tmp/external"), false, true);
        assert_eq!(in_project, project);
        assert_eq!(external, PathBuf::from("/tmp/external"));
    }

    #[test]
    fn weakest_status_orders_disabled_fallback_building_ready() {
        assert_eq!(
            weakest_index_status(IndexStatus::Ready, IndexStatus::Building),
            IndexStatus::Building
        );
        assert_eq!(
            weakest_index_status(IndexStatus::Building, IndexStatus::Fallback),
            IndexStatus::Fallback
        );
        assert_eq!(
            weakest_index_status(IndexStatus::Fallback, IndexStatus::Disabled),
            IndexStatus::Disabled
        );
    }

    #[test]
    fn merge_dedupes_by_canonical_file_line_column() {
        let temp = tempfile::tempdir().expect("temp");
        let file = temp.path().join("file.rs");
        std::fs::write(&file, "needle").expect("write");
        let symlink = temp.path().join("link.rs");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&file, &symlink).expect("symlink");
        #[cfg(windows)]
        std::os::windows::fs::symlink_file(&file, &symlink).expect("symlink");

        let merged = merge_grep_results(
            vec![
                result(vec![grep_match(&file, 1, 1)], false, IndexStatus::Ready),
                result(vec![grep_match(&symlink, 1, 1)], false, IndexStatus::Ready),
            ],
            temp.path(),
            10,
        );

        assert_eq!(merged.matches.len(), 1);
    }

    #[test]
    fn merge_truncated_when_child_truncated_or_pre_merge_exceeds_max() {
        let root = Path::new("/project");
        let child = merge_grep_results(
            vec![result(
                vec![grep_match(Path::new("/project/a.rs"), 1, 1)],
                true,
                IndexStatus::Ready,
            )],
            root,
            10,
        );
        assert!(child.truncated);

        let many = merge_grep_results(
            vec![
                result(
                    vec![grep_match(Path::new("/project/a.rs"), 1, 1)],
                    false,
                    IndexStatus::Ready,
                ),
                result(
                    vec![grep_match(Path::new("/project/b.rs"), 1, 1)],
                    false,
                    IndexStatus::Ready,
                ),
            ],
            root,
            1,
        );
        assert!(many.truncated);
    }

    #[test]
    fn line_details_floors_offset_inside_multibyte_char() {
        let content = "before—after";
        let starts = line_starts(content);
        let dash_byte = content.find('—').expect("em dash");
        let mid_byte = dash_byte + 1;
        assert!(!content.is_char_boundary(mid_byte));
        let (line, column, line_text) = line_details(content, &starts, mid_byte);
        assert_eq!(line, 1);
        assert_eq!(column, content[..dash_byte].chars().count() as u32 + 1);
        assert!(line_text.contains('—'));
    }

    #[test]
    fn line_details_clamps_offset_past_end() {
        let content = "short";
        let starts = line_starts(content);
        let (line, column, _) = line_details(content, &starts, content.len() + 100);
        assert_eq!(line, 1);
        assert_eq!(column, 6);
    }

    #[test]
    fn truncate_at_char_boundary_floors_mid_multibyte_at_byte_cap() {
        let mut prefix = "a".repeat(38);
        prefix.push('—');
        prefix.push_str("tail");
        assert_eq!(prefix.len(), 45);
        assert!(!prefix.is_char_boundary(40));
        let truncated = truncate_at_char_boundary(&prefix, 40);
        assert!(truncated.is_char_boundary(truncated.len()));
        assert!(truncated.ends_with('a'));
        assert!(!truncated.contains('—'));
    }

    #[test]
    fn regex_byte_match_start_mid_char_does_not_panic_in_line_details() {
        use crate::pattern_compile::{CompileOpts, CompileResult};

        let content = "xy—zz";
        let starts = line_starts(content);
        let compiled = match crate::pattern_compile::compile(
            ".",
            CompileOpts {
                multi_line: false,
                ..CompileOpts::default()
            },
        ) {
            CompileResult::Ok(compiled) => compiled,
            other => panic!("expected compiled pattern, got {other:?}"),
        };
        let crate::pattern_compile::CompiledPattern::Regex { compiled, .. } = compiled else {
            panic!("expected regex pattern");
        };
        for matched in compiled.find_iter(content.as_bytes()) {
            let _ = line_details(content, &starts, matched.start());
        }
    }

    #[test]
    fn explicit_file_grep_reports_one_match_for_a_long_line_in_every_arm() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("minified.js");
        let line = format!("start {}", "needle-pad".repeat(100_000));
        std::fs::write(&file, format!("{line}\nsecond needle line\n")).expect("write file");
        let compile = |pattern: &str, literal: bool, case_insensitive: bool| {
            match crate::pattern_compile::compile(
                pattern,
                crate::pattern_compile::CompileOpts {
                    literal,
                    case_insensitive,
                    ..crate::pattern_compile::CompileOpts::default()
                },
            ) {
                crate::pattern_compile::CompileResult::Ok(compiled) => compiled,
                other => panic!("compile {pattern:?}: {other:?}"),
            }
        };
        for pattern in [
            compile("needle", true, false),
            compile("NEEDLE", true, true),
            compile("ne+dle", false, false),
        ] {
            let result = grep_explicit_file(&file, &pattern, 100, IndexStatus::Fallback);
            let found: Vec<(u32, u32)> = result
                .matches
                .iter()
                .map(|matched| (matched.line, matched.column))
                .collect();
            assert_eq!(found, vec![(1, 7), (2, 8)], "{pattern:?}");
            assert_eq!(
                result.matches[0].line_text,
                crate::search_index::bounded_grep_line_text(&line)
            );
            assert!(!result.scan_deadline_reached);
        }
    }

    #[test]
    fn regex_grep_patterns_are_line_oriented_on_explicit_files() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("bash-task.stderr");
        std::fs::write(&file, "\n  566 pass\nx\n").expect("write file");

        let whitespace = compiled_regex(r"^\s+[0-9]+ pass");
        let result = grep_explicit_file(&file, &whitespace, 10, IndexStatus::Fallback);
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].line, 2);
        assert_eq!(result.matches[0].line_text, "  566 pass");
        assert_eq!(result.matches[0].match_text, "  566 pass");

        let negated_class = compiled_regex(r"[^x]+");
        let result = grep_explicit_file(&file, &negated_class, 10, IndexStatus::Fallback);
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].line, 2);
        assert_eq!(result.matches[0].match_text, "  566 pass");
        assert!(result
            .matches
            .iter()
            .all(|matched| !matched.match_text.contains('\n')));

        let explicit_newline = compiled_regex(r"pass\nx");
        let result = grep_explicit_file(&file, &explicit_newline, 10, IndexStatus::Fallback);
        assert!(result.matches.is_empty());

        let literal_newline = match crate::pattern_compile::compile(
            "pass\nx",
            crate::pattern_compile::CompileOpts {
                literal: true,
                ..crate::pattern_compile::CompileOpts::default()
            },
        ) {
            crate::pattern_compile::CompileResult::Ok(pattern) => pattern,
            other => panic!("compile literal newline: {other:?}"),
        };
        let result = grep_explicit_file(&file, &literal_newline, 10, IndexStatus::Fallback);
        assert!(result.matches.is_empty());

        let crlf_file = dir.path().join("crlf.stderr");
        std::fs::write(&crlf_file, "\n  566 pass\r\nx\r\n").expect("write CRLF file");
        for pattern in [r"pass\r\nx", r"\s+x"] {
            let result = grep_explicit_file(
                &crlf_file,
                &compiled_regex(pattern),
                10,
                IndexStatus::Fallback,
            );
            assert!(
                result.matches.is_empty(),
                "{pattern:?}: {:?}",
                result.matches
            );
        }

        let rescan_pattern = compiled_regex(r"foo.*\nbar|hit");
        for content in ["foo hit\nbar\n", "prefix foo hit\nbar\n"] {
            std::fs::write(&file, content).expect("write cross-line case");
            let result = grep_explicit_file(&file, &rescan_pattern, 10, IndexStatus::Fallback);
            assert_eq!(result.matches.len(), 1, "{content:?}");
            assert_eq!(result.matches[0].line, 1, "{content:?}");
            assert_eq!(result.matches[0].line_text, content.lines().next().unwrap());
            assert_eq!(result.matches[0].match_text, "hit", "{content:?}");
        }
    }

    #[test]
    fn grep_explicit_log_bounds_negated_regex_prefix_to_each_line() {
        use std::fmt::Write as _;

        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("focused-tests.log");
        let filler = format!("{}\n", "Build output with no test marker. ".repeat(8));
        let mut content = String::new();
        for test in 0..194 {
            for _ in 0..160 {
                content.push_str(&filler);
            }
            if test < 169 {
                let prefix = if test % 17 == 0 { "\u{200b}" } else { "" };
                writeln!(
                    content,
                    "{prefix}✔ Test name_{test}() passed after 0.005 seconds."
                )
                .unwrap();
            } else {
                content.push_str("✔ Not a passing test\n");
            }
        }
        std::fs::write(&file, content).expect("write log");
        let pattern = compiled_regex(r"^[^✘✔↷]*✔ Test .+ passed after");

        let started = Instant::now();
        let result = grep_explicit_file(&file, &pattern, 200, IndexStatus::Fallback);
        let elapsed = started.elapsed();
        assert!(elapsed < Duration::from_secs(3), "scan took {elapsed:?}");
        assert!(!result.scan_deadline_reached);
        assert_eq!(result.total_matches, 169);
        assert_eq!(result.matches.len(), 169);
        assert_eq!(result.matches[0].line, 161);
        assert_eq!(result.matches[168].line, 169 * 161);
        assert!(result.matches[0].match_text.starts_with('\u{200b}'));
    }

    #[test]
    fn grep_explicit_line_bounds_preserve_file_anchors() {
        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("output.log");
        std::fs::write(&file, "test\ntest\ntest").expect("write log");
        for (regex, expected) in [
            (r"\Atest", 1),
            (r"test\z", 3),
            (r"(?-m)^test", 1),
            (r"(?-m)test$", 3),
        ] {
            let result =
                grep_explicit_file(&file, &compiled_regex(regex), 200, IndexStatus::Fallback);
            assert_eq!(result.total_matches, 1, "{regex}");
            assert_eq!(result.matches[0].line, expected, "{regex}");
        }
    }

    #[test]
    fn grep_explicit_scan_deadline_stops_between_nonmatching_lines() {
        fn scan_now() -> Instant {
            thread_local! {
                // Advance the clock only after the open, the first match,
                // and a line with no match. File reads use real time.
                static CLOCK: (Instant, std::cell::Cell<u32>) =
                    (Instant::now() + Duration::from_secs(60), std::cell::Cell::new(0));
            }
            CLOCK.with(|(start, checks)| {
                checks.set(checks.get() + 1);
                *start + Duration::from_millis(u64::from(checks.get() > 6))
            })
        }

        let dir = tempfile::tempdir().expect("temp dir");
        let file = dir.path().join("output.log");
        let content = format!(
            "✔ Test early\n{}",
            "Build output with no marker.\n".repeat(32_000)
        );
        std::fs::write(&file, content).expect("write log");
        let deadline = GrepScanDeadline::after_with_clock(Duration::from_millis(1), scan_now);
        let pattern = compiled_regex(r"^[^✔]*✔ Test .+");
        let result = grep_explicit_file_until(
            &file,
            &pattern,
            200,
            IndexStatus::Fallback,
            false,
            &deadline,
            Default::default(),
        );

        assert_eq!(
            result.files_searched, 1,
            "the open and read must have completed"
        );
        assert_eq!(result.total_matches, 1);
        assert_eq!(result.matches[0].line, 1);
        assert!(result.engine_capped);
        assert!(result.scan_deadline_reached);
    }

    fn compiled_regex(pattern: &str) -> CompiledPattern {
        match crate::pattern_compile::compile(
            pattern,
            crate::pattern_compile::CompileOpts::default(),
        ) {
            crate::pattern_compile::CompileResult::Ok(compiled) => compiled,
            other => panic!("compile regex {pattern:?}: {other:?}"),
        }
    }
}

/// The folder-walk grep's streamed scan of large files gives exactly what its
/// whole-buffer scan gives, including character columns that depend on the
/// whole file's UTF-8 validity.
#[cfg(test)]
mod streamed_fallback_tests {
    use super::*;

    const STEPS: [usize; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 13, 300];

    #[test]
    fn legacy_nul_compatibility_streamed() {
        legacy_nul_streamed(false);
    }

    #[test]
    fn legacy_nul_compatibility_streamed_with_a_later_gap() {
        legacy_nul_streamed(true);
    }

    fn legacy_nul_streamed(with_gap: bool) {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("output.log");
        let mut bytes = vec![b'x'; 1_995];
        bytes.extend_from_slice(b"\nleft\0right\n");
        if with_gap {
            bytes.extend_from_slice(b"lost");
            bytes.extend([0; 1_500]);
            bytes.extend_from_slice(b"resume\n");
        }
        std::fs::write(&path, bytes).unwrap();
        for needle in ["left.right", "left\0right"] {
            let crate::pattern_compile::CompileResult::Ok(pattern) =
                crate::pattern_compile::compile(needle, Default::default())
            else {
                panic!("pattern compiles");
            };
            assert!(fallback_line_matcher(&pattern).is_some());
            let (rows, counts, _) =
                crate::large_read::with_test_steps(4, 0, || scan(&path, &pattern, 100));
            assert_eq!(counts, [1, 1, 1]);
            assert_eq!((rows[0].line, rows[0].column), (2, 1));
            assert_eq!(rows[0].line_text, "left\0right");
            assert_eq!(rows[0].match_text, "left\0right");
        }
        if with_gap {
            for (needle, count) in [("resume", 1), ("lost.*resume", 0)] {
                let crate::pattern_compile::CompileResult::Ok(pattern) =
                    crate::pattern_compile::compile(needle, Default::default())
                else {
                    panic!("pattern compiles");
                };
                let (rows, counts, _) =
                    crate::large_read::with_test_steps(4, 0, || scan(&path, &pattern, 100));
                assert_eq!(counts, [count, 1, count]);
                if count == 1 {
                    assert_eq!((rows[0].line, rows[0].column), (3, 1_505));
                    assert_eq!(rows[0].line_text, "lost[1,500 zero bytes]resume");
                }
            }
        }
    }

    fn patterns() -> Vec<CompiledPattern> {
        let mut patterns = Vec::new();
        for (pattern, literal, case_insensitive) in [
            ("foo", true, false),
            ("FOO", true, true),
            ("é", true, false),
            ("fo+", false, false),
            ("x*", false, false),
            ("[a-z]+\\d", false, false),
            ("straße", false, true),
            ("é+", false, false),
            ("a|ab", false, false),
            ("z?", false, false),
        ] {
            let compiled = crate::pattern_compile::compile(
                pattern,
                crate::pattern_compile::CompileOpts {
                    literal,
                    case_insensitive,
                    ..crate::pattern_compile::CompileOpts::default()
                },
            );
            let crate::pattern_compile::CompileResult::Ok(compiled) = compiled else {
                panic!("{pattern} compiles");
            };
            assert!(fallback_line_matcher(&compiled).is_some(), "{pattern}");
            patterns.push(compiled);
        }
        patterns
    }

    fn scan(
        path: &Path,
        pattern: &CompiledPattern,
        max_results: usize,
    ) -> (Vec<GrepMatch>, [usize; 3], [bool; 2]) {
        scan_with(
            path,
            pattern,
            max_results,
            None,
            Instant::now() + Duration::from_secs(600),
        )
    }

    fn scan_with(
        path: &Path,
        pattern: &CompiledPattern,
        max_results: usize,
        job_cancellation: Option<&crate::executor::JobCancellation>,
        deadline: Instant,
    ) -> (Vec<GrepMatch>, [usize; 3], [bool; 2]) {
        let total = AtomicUsize::new(0);
        let searched = AtomicUsize::new(0);
        let with_matches = AtomicUsize::new(0);
        let truncated = AtomicBool::new(false);
        let capped = AtomicBool::new(false);
        let rows = fallback_search_file(
            &path.to_path_buf(),
            pattern,
            max_results,
            max_results.saturating_mul(2),
            &total,
            &searched,
            &with_matches,
            &truncated,
            &capped,
            job_cancellation,
            &GrepScanDeadline::at(Some(deadline), Instant::now),
            false,
            Default::default(),
            None,
            false,
        );
        (
            rows,
            [
                total.into_inner(),
                searched.into_inner(),
                with_matches.into_inner(),
            ],
            [truncated.into_inner(), capped.into_inner()],
        )
    }

    #[test]
    fn a_printed_scan_keeps_a_bounded_part_of_each_wide_match() {
        use crate::large_read::{tests::WIDE_SCANS, MATCH_TEXT_BYTES};

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("wide.txt");
        for (pattern, invalid, large_from) in WIDE_SCANS {
            let (bytes, expected) = crate::large_read::tests::wide_lines(40, invalid);
            std::fs::write(&path, &bytes).unwrap();
            let crate::pattern_compile::CompileResult::Ok(pattern) =
                crate::pattern_compile::compile(
                    pattern,
                    crate::pattern_compile::CompileOpts::default(),
                )
            else {
                panic!("pattern compiles");
            };
            assert_eq!(fallback_line_matcher(&pattern).is_some(), !invalid);
            let (printed, whole) = crate::large_read::with_test_steps(4096, large_from, || {
                (
                    grep_explicit_file_with_output(
                        &path,
                        &pattern,
                        100,
                        IndexStatus::Fallback,
                        false,
                        GrepScanOrder::Path.kept_text(),
                    )
                    .matches,
                    grep_explicit_file(&path, &pattern, 100, IndexStatus::Fallback).matches,
                )
            });
            let kept = printed
                .iter()
                .map(|row| (row.match_text.clone(), row.match_full_bytes))
                .collect::<Vec<_>>();
            assert_eq!(kept, expected);
            let kept_bytes: usize = printed.iter().map(|row| row.match_text.capacity()).sum();
            assert!(kept_bytes <= 40 * (MATCH_TEXT_BYTES + 16), "{kept_bytes}");
            assert!(whole.iter().all(|row| row.match_full_bytes.is_none()));
            let place = |row: &GrepMatch| (row.line, row.column, row.line_text.clone());
            assert_eq!(
                printed.iter().map(place).collect::<Vec<_>>(),
                whole.iter().map(place).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn streamed_fallback_scan_matches_whole_read() {
        let directory = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for seed in 1..=6u64 {
            files.push(crate::large_read::generated_lines(
                seed,
                1500,
                seed % 2 == 0,
                seed % 3 != 0,
            ));
        }
        // An invalid byte after every match changes every column; one before
        // them does too.
        let valid = crate::large_read::generated_lines(7, 1500, false, true);
        files.push([valid.as_slice(), &[0xFF]].concat());
        files.push([&[0xFF], valid.as_slice()].concat());
        files.push(valid);
        // The first gap spans the header sniff and the second splits a line.
        // A short zero run in the tail invalidates even matches before it.
        let mut gapped = [vec![0; 1_503], b"foo one\nfoo ".to_vec()].concat();
        gapped.extend([0; 16]);
        gapped.extend_from_slice(b"two\nfoo three\n");
        files.push(gapped.clone());
        gapped.extend_from_slice(b"short\0run\n");
        files.push(gapped);
        for (index, bytes) in files.into_iter().enumerate() {
            let path = directory.path().join(format!("file{index}.txt"));
            std::fs::write(&path, &bytes).unwrap();
            for pattern in patterns() {
                for max_results in [1000, 2] {
                    let whole = crate::large_read::with_test_steps(1, u64::MAX, || {
                        scan(&path, &pattern, max_results)
                    });
                    for step in STEPS {
                        let streamed = crate::large_read::with_test_steps(step, 0, || {
                            scan(&path, &pattern, max_results)
                        });
                        assert_eq!(
                            streamed, whole,
                            "file {index}, {pattern:?}, step {step}, cap {max_results}"
                        );
                    }
                }
            }
        }
    }

    fn foo_literal() -> CompiledPattern {
        patterns().swap_remove(0)
    }

    /// Two matching lines in the first bytes, then lines without a match.
    fn early_matches_file(directory: &Path) -> PathBuf {
        let path = directory.join("early.txt");
        let mut bytes = b"foo one\nfoo two\n".to_vec();
        while bytes.len() < 4096 {
            bytes.extend_from_slice(b"no match on this line\n");
        }
        std::fs::write(&path, &bytes).unwrap();
        path
    }

    /// A large file whose scan is interrupted part way, by its deadline or
    /// by cancellation, gives what an interrupted whole read gives: no rows,
    /// not counted as searched, the scan flagged capped.
    #[test]
    fn interrupted_fallback_scan_gives_what_an_interrupted_whole_read_gives() {
        let directory = tempfile::tempdir().unwrap();
        let path = early_matches_file(directory.path());
        let pattern = foo_literal();
        let later = || Instant::now() + Duration::from_secs(600);
        let interrupted = (Vec::new(), [0; 3], [false, true]);

        let complete = crate::large_read::with_test_steps(64, 0, || {
            scan_with(&path, &pattern, 1000, None, later())
        });
        assert_eq!(complete.0.len(), 2, "{complete:?}");

        // The deadline passes part way through the file.
        let whole = crate::large_read::with_test_steps(64, u64::MAX, || {
            scan_with(&path, &pattern, 1000, None, Instant::now())
        });
        assert_eq!(whole, interrupted);
        let deadline = Instant::now() + Duration::from_millis(300);
        let mut slept = false;
        let streamed = crate::large_read::with_test_steps(64, 0, || {
            crate::large_read::with_step_tap(
                move |read| {
                    if read >= 512 && !slept {
                        slept = true;
                        std::thread::sleep(Duration::from_millis(400));
                    }
                },
                || scan_with(&path, &pattern, 1000, None, deadline),
            )
        });
        assert_eq!(streamed, whole, "deadline");

        // The request is cancelled part way through the file.
        let cancelled_before = crate::executor::JobCancellation::new();
        cancelled_before.request_cancel();
        let whole = crate::large_read::with_test_steps(64, u64::MAX, || {
            scan_with(&path, &pattern, 1000, Some(&cancelled_before), later())
        });
        assert_eq!(whole, interrupted);
        let token = crate::executor::JobCancellation::new();
        let cancel = token.clone();
        let streamed = crate::large_read::with_test_steps(64, 0, || {
            crate::large_read::with_step_tap(
                move |read| {
                    if read >= 512 {
                        cancel.request_cancel();
                    }
                },
                || scan_with(&path, &pattern, 1000, Some(&token), later()),
            )
        });
        assert_eq!(streamed, whole, "cancellation");
    }

    /// Through the arrival-order walk, which shares its counters across
    /// files: a file whose replay stops at the cap ends there, as the
    /// whole-buffer scan does, without visiting the repeats left on its last
    /// line (whose stop check would flag the engine capped).
    #[test]
    fn arrival_order_walk_matches_whole_read_when_a_replay_stops() {
        let project = tempfile::tempdir().unwrap();
        // Either file can come first: the first records its line, the
        // second's line is the cap's overflow, with a repeat after it.
        for name in ["a.txt", "b.txt"] {
            let mut bytes = b"foo foo\n".to_vec();
            while bytes.len() < 2048 {
                bytes.extend_from_slice(b"padding line\n");
            }
            std::fs::write(project.path().join(name), bytes).unwrap();
        }
        let pattern = foo_literal();
        // One worker thread, so the walk's scans run where the test step
        // settings are.
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap();
        let run = |step: usize, threshold: u64| {
            pool.install(|| {
                crate::large_read::with_test_steps(step, threshold, || {
                    let result = fallback_grep_with_limits(
                        project.path(),
                        project.path(),
                        project.path(),
                        &pattern,
                        &PathFilters::default(),
                        1,
                        IndexStatus::Building,
                        None,
                        10,
                        FALLBACK_WALK_BUDGET,
                    );
                    (
                        result.matches,
                        result.total_matches,
                        result.files_searched,
                        result.files_with_matches,
                        result.truncated,
                        result.engine_capped,
                    )
                })
            })
        };
        let whole = run(8, u64::MAX);
        assert!(
            whole.4 && !whole.5,
            "the cap truncates without capping the engine: {whole:?}"
        );
        for step in [1, 3, 8, 64] {
            assert_eq!(run(step, 0), whole, "step {step}");
        }
    }

    /// At the real 1 MiB step, over a file of a few steps with a line longer
    /// than a step and invalid UTF-8, the streamed scan finds what the whole
    /// read finds.
    #[test]
    fn streamed_fallback_scan_matches_whole_read_at_the_real_step_size() {
        let step = crate::large_read::STEP_BYTES;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("steps.txt");
        let mut bytes = crate::large_read::generated_lines(11, step + 1000, false, true);
        bytes.extend(std::iter::repeat_n(b'x', step + step / 2));
        bytes.extend_from_slice("foo é Straße\n".as_bytes());
        bytes.extend(crate::large_read::generated_lines(12, step, true, false));
        std::fs::write(&path, &bytes).unwrap();
        for pattern in patterns() {
            for max_results in [100_000, 2] {
                let whole = crate::large_read::with_test_steps(step, u64::MAX, || {
                    scan(&path, &pattern, max_results)
                });
                let streamed = crate::large_read::with_test_steps(step, 0, || {
                    scan(&path, &pattern, max_results)
                });
                assert_eq!(streamed, whole, "{pattern:?}, cap {max_results}");
            }
        }
    }
    #[test]
    fn audit1432_single_line_over_ceiling_keeps_allocation_below_the_file_size() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("single-line.txt");
        let mut bytes = vec![b'x'; 17 << 20];
        let end = bytes.len();
        bytes[end - 3..].copy_from_slice(b"foo");
        std::fs::write(&path, bytes).unwrap();
        let pattern = foo_literal();
        let _scope = crate::bounded_io::enter_disclosure_if_absent();
        let ((rows, counts, _), volume, largest) =
            crate::test_allocations::count_bytes_and_largest(|| scan(&path, &pattern, 10));
        eprintln!("single-line scan: allocated_bytes={volume}, largest_allocation_bytes={largest}");
        assert!(rows.is_empty());
        assert_eq!(counts[0], 0);
        assert!(
            largest <= crate::large_read::WHOLE_READ_CEILING as usize + 1,
            "largest allocation={largest}"
        );
        assert!(
            volume
                < crate::large_read::WHOLE_READ_CEILING as usize
                    + 4 * crate::large_read::STEP_BYTES,
            "allocation volume={volume}, largest={largest}"
        );
        let mut response =
            crate::protocol::Response::success("allocation-skip", serde_json::json!({}));
        crate::bounded_io::disclose_large_read_skips(&mut response);
        assert_eq!(response.data["complete"], false);
        assert_eq!(
            response.data["skipped_files"][0]["file"],
            serde_json::json!(path)
        );
    }
}

//! Comparing a bound checkout with the disk when a route binds its root.
//!
//! One bind reaches here several times: [`rebind_configured`] as its
//! configure succeeds, then [`root_bound`] from the command's dispatch and
//! again from each run of its configure tail. The first one asks for a
//! comparison, and `gap_retry` keeps that request until a comparison that
//! started after it succeeds, so the later calls ask for none of their own.
//!
//! A comparison reads the stat of every file, unless the root's watcher makes
//! that unnecessary. It does when the last whole comparison began while the
//! same watcher ran and nothing has broken its reports since
//! ([`WatcherCoverage`]): the watcher has then heard of every later change.
//! Events take time to arrive, so the comparison creates a cookie folder and
//! waits until the watcher filter meets it. The filter takes events in the
//! order the system reported them, and notes what it reports before it goes
//! on, so by then it has noted every change made before the bind. Those paths
//! are recorded here, because the watcher drain may not have run yet. If the
//! cookie is late, or arrives after the reports broke, every file is compared
//! after all.
//!
//! The call graph is reported building for as long as a comparison is owed,
//! waiting for a cookie included, so only a query that needs exact answers
//! waits. The bind itself never does.

use super::gap_retry::GapAttempt;
use super::*;
use crate::data_layer::host::WatcherCoverage;
use crate::watcher_backend::{cookie, counters::watcher_counters_for_root};
use outside_rules::OutsideRules;

mod outside_rules;

/// How long a comparison waits for the watcher to report its cookie. Events
/// arrive within some tens of milliseconds, so a cookie that takes longer
/// means a watcher or a host too slow to wait for.
const COOKIE_WAIT: Duration = Duration::from_secs(1);

/// How old the last whole comparison may be before a bind makes another in
/// the background. It bounds how long a change of a kind nobody knows the
/// watcher to miss stays unnoticed.
const WHOLE_COMPARISON_EVERY: Duration = Duration::from_secs(600);

/// How long after a background comparison an event for a change it found may
/// still arrive. Only then is the change known to be unreported.
const LATE_REPORTS: Duration = Duration::from_secs(5);

/// The executor request of a comparison that follows a watcher's start.
pub(super) const AFTER_WATCHER_START: &str = "data-layer-watcher-start-compare";
pub(super) const WITHOUT_WATCHER: &str = "data-layer-unwatched-compare";

const UNWATCHED_PAUSE: Duration = Duration::from_secs(3 * 60);

struct FinishedComparison {
    ended: Instant,
    pause: Duration,
}

impl FinishedComparison {
    fn new(started: Instant, ended: Instant) -> Self {
        Self {
            ended,
            pause: UNWATCHED_PAUSE.max(ended.saturating_duration_since(started).saturating_mul(10)),
        }
    }
}

/// What the watcher can vouch for, and who waits for its word.
#[derive(Default)]
pub(super) struct Rebind {
    /// When the last scan of every file that has ended began.
    scanned: Option<Instant>,
    last_comparison: Option<FinishedComparison>,
    /// When the root's newest watcher began to report, until a comparison
    /// for it starts.
    pub(super) watching: Option<Instant>,
    /// The last whole comparison, while the watcher may still vouch for it.
    proven: Option<Proof>,
    /// The comparison that waits for its cookie.
    waiting: Option<Waiting>,
    /// Reports the changes a background comparison found, once late events
    /// have had time to arrive.
    late_reports: Option<crate::shared_timer::Timer>,
    #[cfg(any(test, feature = "test-support"))]
    unwatched_walk_gate: Option<UnwatchedWalkGate>,
}

#[cfg(any(test, feature = "test-support"))]
struct UnwatchedWalkGate {
    reached: crossbeam_channel::Sender<()>,
    resume: crossbeam_channel::Receiver<()>,
    checkpoints: std::sync::atomic::AtomicUsize,
}

impl Rebind {
    /// For a checkout whose opening scanned every file from `scanned` on.
    pub(super) fn scanned_at(scanned: Instant) -> Self {
        Self {
            scanned: Some(scanned),
            last_comparison: Some(FinishedComparison::new(scanned, Instant::now())),
            ..Self::default()
        }
    }

    fn unwatched_due(&self, now: Instant) -> bool {
        self.last_comparison
            .as_ref()
            .is_none_or(|last| now.saturating_duration_since(last.ended) > last.pause)
    }
}

/// A whole comparison, with the circumstances read before it began.
pub(super) struct Proof {
    coverage: WatcherCoverage,
    rules: OutsideRules,
    at: Instant,
}

/// A comparison that waits for the watcher to report `cookie`.
struct Waiting {
    cookie: PathBuf,
    coverage: WatcherCoverage,
    attempt: GapAttempt,
    _deadline: crate::shared_timer::Timer,
}

impl Work {
    /// Called before a whole comparison starts. `None` when the watcher
    /// cannot vouch for it afterwards.
    pub(super) fn begin_proof(&self) -> Option<Proof> {
        let at = Instant::now();
        // A rule that changes during the comparison must not count as one it
        // applied, nor a report that breaks as one it covered.
        let rules = OutsideRules::read(self.checkout.root());
        let coverage = self.gap_retry.lock().coverage.clone();
        self.rebind.lock().proven = None;
        // Comparing every file also covers what the watcher has heard so far.
        watcher_counters_for_root(self.checkout.root()).take_heard();
        // Before the first publication there is nothing to compare with.
        self.checkout.state_now()?;
        Some(Proof {
            coverage: coverage?,
            rules,
            at,
        })
    }

    /// Keeps the `proof` of a whole comparison that succeeded.
    pub(super) fn end_proof(&self, proof: Option<Proof>) {
        self.rebind.lock().proven = proof;
    }

    /// The circumstances of the last whole comparison, when it covers every
    /// file but those the watcher has heard of since.
    fn vouched(&self) -> Option<WatcherCoverage> {
        let coverage = {
            let gap = self.gap_retry.lock();
            gap.open_for_the_watcher()?;
            gap.coverage.clone()?
        };
        if self.checkout.status().uncompared {
            return None;
        }
        let rules = OutsideRules::read(self.checkout.root());
        let rebind = self.rebind.lock();
        let proven = rebind.proven.as_ref()?;
        (proven.coverage == coverage && proven.rules == rules).then_some(coverage)
    }

    /// Notes that a scan of every file, begun at `scanned`, has ended.
    pub(super) fn note_scanned(&self, scanned: Instant) {
        let mut rebind = self.rebind.lock();
        rebind.scanned = rebind.scanned.max(Some(scanned));
        rebind.last_comparison = Some(FinishedComparison::new(scanned, Instant::now()));
    }

    /// Compares every file once the root's watcher reports, from `watching`
    /// on, unless a scan begun later has: nothing reported a change made
    /// after the last scan and before the watcher. The comparison waits its
    /// turn behind those of other roots and holds up no query. It is left out
    /// when the root is unbound by then, since its next bind compares.
    pub(super) fn compare_after_watcher_start(self: &Arc<Self>, watching: Instant) {
        self.rebind.lock().watching = Some(watching);
        let weak = Arc::downgrade(self);
        self.runner
            .run(AFTER_WATCHER_START, Pool::Refresh, move || {
                let Some(work) = weak.upgrade() else { return };
                if work.stopped.load(Ordering::Acquire)
                    || crate::executor::current_job_root_unbound()
                {
                    return;
                }
                work.run_comparison_after_watcher_start();
            });
    }

    fn run_comparison_after_watcher_start(self: &Arc<Self>) {
        let watching = {
            let mut rebind = self.rebind.lock();
            match rebind.watching.take() {
                Some(watching) if rebind.scanned < Some(watching) => watching,
                _ => return,
            }
        };
        // The build may have scanned before the watcher began to report, and
        // before its publication there may be nothing to compare with.
        let weak = Arc::downgrade(self);
        if self.checkout.defer_while_building(move || {
            if let Some(work) = weak.upgrade() {
                work.compare_after_watcher_start(watching);
            }
        }) {
            return;
        }
        let started = Instant::now();
        match self.checkout.rescan_on_one_thread() {
            Ok(changed) => {
                self.note_scanned(started);
                if changed.is_empty() {
                    return;
                }
                crate::slog_info!(
                    "data layer found {} change(s) in {} from before its file watcher started",
                    changed.len(),
                    self.checkout.root().display()
                );
                if let Some(settle) = &self.settle {
                    settle.note_change();
                }
                self.catch_up(Publish::WhenMany, false);
            }
            // The next bind compares the files again.
            Err(DataError::Cancelled) => {}
            Err(error) => crate::slog_warn!(
                "data layer could not compare {} with its files after its watcher started: {error}",
                self.checkout.root().display()
            ),
        }
    }

    /// Goes on with the comparison that waits for `cookie`, if one does.
    /// `breaks` counts how often the watcher's reports had broken when the
    /// filter met it; `None` when they are incomplete or the cookie is late.
    fn cookie_met(&self, cookie: &Path, breaks: Option<u64>) {
        let waiting = {
            let mut rebind = self.rebind.lock();
            rebind.waiting.take_if(|waiting| waiting.cookie == cookie)
        };
        let Some(waiting) = waiting else {
            return;
        };
        // Events lost before the cookie arrived have broken the reports by
        // now, so the cookie proves nothing then.
        if breaks == Some(waiting.coverage.breaks) {
            self.runner.run(RESCAN_REQUEST, Pool::Refresh, move || {
                waiting.attempt.compare_heard_paths();
            });
        } else {
            crate::slog_debug!(
                "data layer compares every file of {}: its watcher {}",
                self.checkout.root().display(),
                if breaks.is_some() {
                    "lost events"
                } else {
                    "did not report a cookie in time"
                }
            );
            self.compare_every_file_after(waiting);
        }
    }

    /// Has a comparison that waits for a cookie read every file now.
    pub(super) fn stop_waiting_for_cookie(&self) {
        let waiting = self.rebind.lock().waiting.take();
        if let Some(waiting) = waiting {
            self.compare_every_file_after(waiting);
        }
    }

    fn compare_every_file_after(&self, waiting: Waiting) {
        self.runner.run(RESCAN_REQUEST, Pool::Refresh, move || {
            waiting.abandon().compare_every_file();
        });
    }

    /// Drops the waiting comparison of a checkout that serves nobody any
    /// more.
    pub(super) fn forget_cookie(&self) {
        let waiting = self.rebind.lock().waiting.take();
        drop(waiting.map(Waiting::abandon));
    }

    /// Reads files again that the scan left out only because AFT couldn't tell
    /// yet whether they are second names of closed files. No change on disk
    /// follows when it can. Lasts as long as the returned listener.
    pub(super) fn read_again_when_answered(self: &Arc<Self>) -> aft_base::opened_floor::Listener {
        let work = Arc::downgrade(self);
        let listener: aft_base::opened_floor::Listener = Arc::new(move || {
            if let Some(work) = work.upgrade() {
                work.read_unread_files();
            }
        });
        aft_base::opened_floor::tell_when_complete(&listener);
        // The answer can have come after the scan and before this.
        if !self.checkout.unread_paths().is_empty() {
            self.read_unread_files();
        }
        listener
    }

    fn read_unread_files(self: &Arc<Self>) {
        let work = Arc::clone(self);
        self.runner
            .run("data-layer-unread-files", Pool::Refresh, move || {
                if work.stopped.load(Ordering::Acquire) {
                    return;
                }
                // A build that scanned before publishes the files as unread.
                let weak = Arc::downgrade(&work);
                if work.checkout.defer_while_building(move || {
                    if let Some(work) = weak.upgrade() {
                        work.read_unread_files();
                    }
                }) {
                    return;
                }
                let unread: Vec<_> = work.checkout.unread_paths().into_iter().collect();
                if unread.is_empty() {
                    return;
                }
                match record_paths(&work.checkout, &unread) {
                    Ok(()) => {
                        if let Some(settle) = &work.settle {
                            settle.note_change();
                        }
                        work.catch_up(Publish::WhenMany, false);
                    }
                    Err(error) => crate::slog_warn!(
                        "data layer could not read files of {} again: {error}",
                        work.checkout.root().display()
                    ),
                }
            });
    }

    fn compare_without_watcher(
        self: &Arc<Self>,
        clock: impl Fn() -> Instant + Send + 'static,
        still_unwatched: impl FnOnce() -> bool + Send + 'static,
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        if !self.rebind.lock().unwatched_due(clock())
            || self.comparing_in_background.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let flag = ClearOnDrop(Arc::clone(&self.comparing_in_background));
        let work = Arc::clone(self);
        self.runner
            .run_deferred(WITHOUT_WATCHER, Pool::Refresh, move || {
                let _flag = flag;
                let started = clock();
                if cancelled()
                    || work.stopped.load(Ordering::Acquire)
                    || crate::executor::current_job_cancelled()
                    || !still_unwatched()
                    || work.rescanning.load(Ordering::Acquire)
                    || !work.rebind.lock().unwatched_due(started)
                    || work.checkout.state_now().is_none()
                {
                    return;
                }
                let cancellation = aft_store::scan::ScanCancellation::new({
                    let work = Arc::clone(&work);
                    let job = crate::executor::current_job_cancellation();
                    #[cfg(any(test, feature = "test-support"))]
                    let gate = work.rebind.lock().unwatched_walk_gate.take();
                    move || {
                        #[cfg(any(test, feature = "test-support"))]
                        if let Some(gate) = &gate {
                            if gate.checkpoints.fetch_add(1, Ordering::Relaxed) == 3 {
                                let _ = gate.reached.send(());
                                let _ = gate.resume.recv();
                            }
                        }
                        cancelled()
                            || work.stopped.load(Ordering::Acquire)
                            || job
                                .as_ref()
                                .is_some_and(|job| job.cancel_already_requested())
                    }
                });
                let compared = work.checkout.rescan_quietly(Some(cancellation));
                let ended = clock();
                work.rebind.lock().last_comparison = Some(FinishedComparison::new(started, ended));
                let (files, changed) = compared
                    .as_ref()
                    .map_or((0, 0), |scan| (scan.files, scan.changed.len()));
                tracing::debug!(
                    root = %work.checkout.root().display(),
                    files,
                    changed,
                    ms = ended.saturating_duration_since(started).as_millis() as u64,
                    applied = compared.is_ok(),
                    "a project without a file watcher was compared with its index"
                );
                // This scan cannot prove the watcher reported every later
                // change or finish a separately requested loss recovery.
                if changed != 0 {
                    if let Some(settle) = &work.settle {
                        settle.note_change();
                    }
                    work.catch_up(Publish::WhenMany, false);
                    // A few changes alone start no publication, which would
                    // otherwise prepare new documents for search by meaning.
                    work.documents_changed();
                }
            });
    }

    /// Compares every file on one thread, without holding up a query, when
    /// the last whole comparison is old. A change it finds that nothing
    /// reported tells of a kind of change the watcher misses, so it is
    /// logged.
    fn compare_in_background_if_due(self: &Arc<Self>) {
        let coverage = {
            let rebind = self.rebind.lock();
            match &rebind.proven {
                Some(proven) if proven.at.elapsed() >= WHOLE_COMPARISON_EVERY => {
                    proven.coverage.clone()
                }
                _ => return,
            }
        };
        if self.comparing_in_background.swap(true, Ordering::AcqRel) {
            return;
        }
        let flag = ClearOnDrop(Arc::clone(&self.comparing_in_background));
        let work = Arc::clone(self);
        self.runner
            .run("data-layer-background-compare", Pool::Refresh, move || {
                let _flag = flag;
                if work.stopped.load(Ordering::Acquire) {
                    return;
                }
                let counters = watcher_counters_for_root(work.checkout.root());
                let breaks = counters.reporting_breaks();
                let rules = OutsideRules::read(work.checkout.root());
                let started = Instant::now();
                counters.start_collecting();
                let before = work.checkout.state_now();
                let changed = match work.checkout.rescan_on_one_thread() {
                    Ok(changed) => changed,
                    Err(error) => {
                        counters.stop_collecting();
                        // The next bind tries again.
                        if !matches!(error, DataError::Cancelled) {
                            crate::slog_warn!(
                                "data layer could not compare {} with its files in the background: {error}",
                                work.checkout.root().display()
                            );
                        }
                        return;
                    }
                };
                work.note_scanned(started);
                if let Some(proven) = &mut work.rebind.lock().proven {
                    if proven.coverage == coverage && proven.rules == rules {
                        proven.at = started;
                    }
                }
                if changed.is_empty() {
                    counters.stop_collecting();
                    return;
                }
                if let Some(settle) = &work.settle {
                    settle.note_change();
                }
                work.catch_up(Publish::WhenMany, false);
                work.documents_changed();
                let weak = Arc::downgrade(&work);
                let at = Instant::now() + LATE_REPORTS;
                let timer = crate::shared_timer::Timer::at(at, move || {
                    let work = weak.upgrade()?;
                    let counters = watcher_counters_for_root(work.checkout.root());
                    let heard = counters.stop_collecting()?;
                    // Lost events were announced as lost.
                    if counters.reporting_breaks() == breaks {
                        work.log_unreported(&changed, &heard, before.as_deref());
                    }
                    None
                });
                work.rebind.lock().late_reports = timer.ok();
            });
    }

    /// Logs the kinds of the `changed` paths that the watcher has not
    /// `heard` of.
    fn log_unreported(
        &self,
        changed: &[Vec<u8>],
        heard: &BTreeSet<PathBuf>,
        before: Option<&aft_store::checkout::CheckoutState>,
    ) {
        let root = canonical_root(&self.checkout);
        let reported = heard
            .iter()
            .filter_map(|path| relative_to(&root, path)?)
            .collect();
        let after = self.checkout.state_now();
        if let Some(kinds) = unreported_kinds(changed, &reported, before, after.as_deref()) {
            crate::slog_info!(
                "data layer found changes in {} that the file watcher did not report: {kinds}",
                self.checkout.root().display()
            );
        }
    }
}

impl DataCheckout {
    /// Compares the files after an answer from an unwatched checkout. Unlike
    /// loss recovery, this leaves the current view available to exact readers
    /// while the comparison runs.
    #[doc(hidden)]
    pub fn compare_without_watcher(
        &self,
        clock: impl Fn() -> Instant + Send + 'static,
        still_unwatched: impl FnOnce() -> bool + Send + 'static,
        cancelled: impl Fn() -> bool + Send + Sync + 'static,
    ) {
        self.work
            .compare_without_watcher(clock, still_unwatched, cancelled);
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn set_unwatched_comparison_end_for_test(&self, ended: Instant) {
        self.work.rebind.lock().last_comparison = Some(FinishedComparison::new(ended, ended));
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn unwatched_comparison_in_flight_for_test(&self) -> bool {
        self.work.comparing_in_background.load(Ordering::Acquire)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[doc(hidden)]
    pub fn hold_unwatched_walk_for_test(
        &self,
    ) -> (
        crossbeam_channel::Receiver<()>,
        crossbeam_channel::Sender<()>,
    ) {
        let (reached, entered) = crossbeam_channel::bounded(1);
        let (release, resume) = crossbeam_channel::bounded(1);
        self.work.rebind.lock().unwatched_walk_gate = Some(UnwatchedWalkGate {
            reached,
            resume,
            checkpoints: Default::default(),
        });
        (entered, release)
    }
}

impl GapAttempt {
    /// Compares what the watcher does not vouch for, or every file when it
    /// vouches for none.
    pub(super) fn compare_what_the_watcher_leaves(self) {
        let refused = match self.work.vouched() {
            Some(coverage) => self.wait_for_cookie(coverage),
            None => Err(self),
        };
        if let Err(attempt) = refused {
            attempt.compare_every_file();
        }
    }

    /// Creates a cookie and leaves the attempt waiting for the watcher to
    /// meet it. Gives the attempt back when that is not possible.
    fn wait_for_cookie(mut self, coverage: WatcherCoverage) -> Result<(), Self> {
        let work = Arc::clone(&self.work);
        // The cookie proves something for the requests made before it.
        let Some(request) = work.gap_retry.lock().open_for_the_watcher() else {
            return Err(self);
        };
        self.cover(request);
        let root = work.checkout.root();
        let counters = watcher_counters_for_root(root);
        let path = cookie::new_path(&counters, root);
        let (weak, late) = (Arc::downgrade(&work), path.clone());
        let deadline = crate::shared_timer::Timer::at(Instant::now() + COOKIE_WAIT, move || {
            if let Some(work) = weak.upgrade() {
                work.cookie_met(&late, None);
            }
            None
        });
        let Ok(deadline) = deadline else {
            return Err(self);
        };
        // It waits before the folder exists: the filter can meet the cookie
        // before this thread runs again.
        work.rebind.lock().waiting = Some(Waiting {
            cookie: path.clone(),
            coverage,
            attempt: self,
            _deadline: deadline,
        });
        let (weak, met) = (Arc::downgrade(&work), path.clone());
        counters.expect_cookie(
            path.clone(),
            Box::new(move |breaks| {
                if let Some(work) = weak.upgrade() {
                    work.cookie_met(&met, breaks);
                }
            }),
        );
        // An empty folder proves the watcher's place in the event stream and
        // never shows up in `git status` when it stands in the project root.
        if std::fs::create_dir(&path).is_ok() {
            return Ok(());
        }
        let waiting = {
            let mut rebind = work.rebind.lock();
            rebind.waiting.take_if(|waiting| waiting.cookie == path)
        };
        waiting.map_or(Ok(()), |waiting| Err(waiting.abandon()))
    }

    /// Records the paths the watcher has heard of, now that its cookie proves
    /// that no other file changed, and those whose changes it may not hear
    /// of.
    fn compare_heard_paths(mut self) {
        let work = Arc::clone(&self.work);
        if work.stopped.load(Ordering::Acquire) {
            return;
        }
        let root = canonical_root(&work.checkout);
        let heard = watcher_counters_for_root(&root).take_heard();
        let paths = heard
            .iter()
            .filter_map(|path| relative_to(&root, path))
            // A name that index bytes can't hold has no path the checkout can record.
            .collect::<Option<BTreeSet<_>>>()
            .map(|mut paths| {
                paths.extend(work.checkout.unread_paths());
                paths.into_iter().collect::<Vec<_>>()
            });
        let recorded = paths.as_ref().map(|paths| {
            if paths.is_empty() {
                return Ok(());
            }
            record_paths(&work.checkout, paths)
        });
        match recorded {
            Some(Ok(())) => {}
            Some(Err(error)) => {
                crate::slog_warn!(
                    "data layer could not record changes under {}: {error}",
                    root.display()
                );
                return self.compare_every_file();
            }
            None => return self.compare_every_file(),
        }
        let count = paths.map_or(0, |paths| paths.len());
        crate::slog_debug!(
            "data layer relies on the watcher of {} for a bind; {count} path(s) compared",
            root.display(),
        );
        self.covered_by_watcher();
        if let Some(settle) = work.settle.as_ref().filter(|_| count > 0) {
            settle.note_change();
        }
        let requested = work.gap_retry.lock().requested();
        work.catch_up_after_comparing(requested);
        drop(self);
        work.compare_in_background_if_due();
    }
}

impl Waiting {
    /// Stops waiting. The filter removes a cookie folder it meets; it may never
    /// meet this one, so it is removed here.
    fn abandon(self) -> GapAttempt {
        let root = self.attempt.work.checkout.root();
        watcher_counters_for_root(root).forget_cookie(&self.cookie);
        let _ = crate::watcher_markers::remove_marker(&self.cookie);
        self.attempt
    }
}

/// The checkout's root as the watcher spells it.
fn canonical_root(checkout: &Checkout) -> PathBuf {
    std::fs::canonicalize(checkout.root()).unwrap_or_else(|_| checkout.root().to_path_buf())
}

/// `path` as the checkout under `root` records it. Outer `None` when it lies
/// outside, inner `None` when index bytes can't hold its name.
fn relative_to(root: &Path, path: &Path) -> Option<Option<Vec<u8>>> {
    let relative = path.strip_prefix(root).ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    Some(aft_store::scan::path_bytes(relative).ok())
}

/// What kinds of path `changed` holds beyond those `reported`, themselves or
/// by a folder above them, with how many of each: `None` when there is none.
fn unreported_kinds(
    changed: &[Vec<u8>],
    reported: &BTreeSet<Vec<u8>>,
    before: Option<&aft_store::checkout::CheckoutState>,
    after: Option<&aft_store::checkout::CheckoutState>,
) -> Option<String> {
    use aft_store::checkout::PathKind;
    let mut kinds = std::collections::BTreeMap::<String, usize>::new();
    for path in changed {
        let covered = reported.contains(path)
            || path
                .iter()
                .enumerate()
                .any(|(at, byte)| *byte == b'/' && reported.contains(&path[..at]));
        if covered {
            continue;
        }
        let record = |state: Option<&aft_store::checkout::CheckoutState>| {
            state.and_then(|state| state.get(path)).cloned()
        };
        let (was, is) = (record(before), record(after));
        let what = match (&was, &is) {
            (None, _) => "new",
            (_, None) => "removed",
            _ => "changed",
        };
        let text = String::from_utf8_lossy(path);
        let relative = Path::new(text.as_ref());
        let kind = match is.or(was).map(|record| record.kind) {
            Some(PathKind::Symlink) => "symlink".to_string(),
            Some(PathKind::Unreadable) => "unreadable file".to_string(),
            _ => relative.extension().map_or_else(
                || "file without extension".to_string(),
                |extension| format!(".{} file", extension.to_string_lossy()),
            ),
        };
        let folder = relative
            .parent()
            .into_iter()
            .flat_map(Path::components)
            .map(|part| part.as_os_str().to_string_lossy())
            .find(|part| part.starts_with('.'))
            .map(|part| format!(" in {part}"))
            .unwrap_or_default();
        *kinds.entry(format!("{what} {kind}{folder}")).or_default() += 1;
    }
    (!kinds.is_empty()).then(|| {
        kinds
            .into_iter()
            .map(|(kind, count)| format!("{kind} ({count})"))
            .collect::<Vec<_>>()
            .join(", ")
    })
}

/// Called as a configure of `ctx`'s root succeeds, before its reply: when the
/// root's checkout was bound before, asks for its comparison with the disk
/// now, so the call graph reports building before the reply and a query sent
/// right after it waits for what the comparison finds. The bind itself waits
/// for nothing. Binds nothing.
#[doc(hidden)]
pub fn rebind_configured(ctx: &dyn crate::data_layer::host::IndexHost) {
    use crate::data_layer::surfaces::DataCheckoutProbe;
    let configure = ctx.note_configured();
    if let Some(DataCheckoutProbe::Bound(checkout)) = ctx.probe_data_checkout() {
        if checkout.bound_once.load(Ordering::Acquire) {
            checkout
                .work
                .compare_for_configure(configure, ctx.watcher_coverage());
        }
    }
}

/// Has a root's checkout catch up as a configure binds the root: binds it on
/// the root's first bind, then builds it or refreshes its call graph (unless
/// only workers bind the root and nobody has used that graph yet), and
/// fills meaning search's vectors, as its root's maintenance. A configure
/// tail calls it, so the work starts when the root is bound rather than at
/// the first query.
///
/// Opening the checkout compared its files with what was published. A later
/// bind of the same checkout makes sure of them again, once: files can change
/// while the root is unbound and nothing watches it, or just before a
/// configure whose watcher event has not arrived yet.
#[doc(hidden)]
pub fn root_bound(ctx: &dyn crate::data_layer::host::IndexHost) {
    #[cfg(feature = "wasm-grammars")]
    crate::grammar::configure(&ctx.config());
    use crate::data_layer::bound_checkouts::{note_root, RootKind};
    if let Some(root) = ctx.canonical_cache_root_opt() {
        // A folder of repositories is checked first: configure switches its
        // own indexes off, which alone would withhold it.
        let kind = if ctx
            .config()
            .project_root
            .as_deref()
            .and_then(crate::data_layer::parent_session::session_for_root)
            .is_some()
        {
            RootKind::Repositories
        } else if ctx.data_layer_withheld().is_some() {
            RootKind::Withheld
        } else {
            RootKind::Own
        };
        note_root(&root, kind);
    }
    if let Some(checkout) = ctx.data_checkout() {
        checkout.configure_documents(ctx);
        let configures = ctx.configures();
        // A configure cannot ask for its comparison while the checkout is
        // only being bound, or while another thread holds it.
        if checkout.bound_once.swap(true, Ordering::AcqRel)
            && !checkout.work.configures_have_asked(configures)
        {
            checkout
                .work
                .compare_for_configure(configures, ctx.watcher_coverage());
        } else {
            checkout.work.catch_up_after_bind();
            checkout.work.resume_refused_comparison();
        }
        checkout
            .work
            .meaning
            .configure_for_root(true, || ctx.data_meaning_config());
        checkout.meaning_and_request_fill();
    }
}

#[cfg(test)]
mod tests;

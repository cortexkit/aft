//! Comparing a checkout with its files until a comparison covers every request.
//!
//! The watcher can lose changes, a change can fail to be recorded, and a bind
//! follows time in which nothing watched the files. Each of these asks here
//! for one comparison. A request made while a comparison runs is kept, since
//! the running scan may already have passed the file that changed, and one
//! more comparison covers all such requests together.
//!
//! A comparison that fails is tried again after a growing wait. After
//! [`COMPARE_TRIES`] failures in a row the checkout reports the failure and no
//! timer runs. The request stays: the next bind, recorded change, query or
//! finished build tries once more, no sooner than the last wait allows.

use super::*;
use crate::data_layer::host::WatcherCoverage;

/// The wait after the first failed comparison; each failure in a row doubles
/// it, up to [`COMPARE_RETRY_MAX`].
const COMPARE_RETRY: Duration = Duration::from_secs(2);
const COMPARE_RETRY_MAX: Duration = Duration::from_secs(300);

/// The longest wait between comparisons that succeed but find another request.
const COMPARE_REPEAT_MAX: Duration = Duration::from_secs(30);

/// Failures in a row before the checkout reports that it can't be compared.
const COMPARE_TRIES: u32 = 6;

type Done = Box<dyn FnOnce(bool) + Send>;

#[derive(Default)]
pub(super) struct GapRetry {
    /// Counts the requests made. A comparison covers those made before it
    /// started.
    request: u64,
    /// The newest request a comparison covered.
    covered: u64,
    running: bool,
    /// The newest request when a comparison was left to the end of a build.
    waiting_for_build: Option<u64>,
    /// A request came from a bind, whose follow-up refresh can run even when
    /// only worker routes bind the root (see [`Work::bind_refreshes`]).
    requested: bool,
    /// The newest request that only a comparison of every file covers. The
    /// watcher may cover a request made by a bind (see [`rebind`]).
    whole: u64,
    /// The request made for the newest loss of events.
    lost: u64,
    /// How the watcher covered the root at the newest bind.
    pub(super) coverage: Option<WatcherCoverage>,
    /// The newest configure of the root that made a request, as
    /// [`IndexHost::configures`](crate::data_layer::host::IndexHost::configures)
    /// counts them.
    configure: Option<u64>,
    /// Who to tell, with the request that must be covered first.
    done: Vec<(u64, Done)>,
    /// `in_a_row` counts failures.
    retry: BuildRetry,
    /// Comparisons in a row that ran but left a newer request open, or that
    /// the executor refused.
    unfinished: u32,
    /// The executor refused the last attempt, so nothing is known about the
    /// files and a bind need not wait.
    refused: bool,
    /// The checkout reports that the comparison failed; no timer runs unless
    /// someone asks again.
    failed: bool,
    #[cfg(test)]
    pub(super) first_wait: Option<Duration>,
}

impl GapRetry {
    fn owed(&self) -> bool {
        self.covered < self.request
    }

    /// Whether a bind made one of the open requests.
    pub(super) fn requested(&self) -> bool {
        self.requested
    }

    /// The newest request, when the watcher may cover every one still open.
    pub(super) fn open_for_the_watcher(&self) -> Option<u64> {
        (self.whole <= self.covered).then_some(self.request)
    }

    fn wait(&self, in_a_row: u32) -> Duration {
        #[cfg(test)]
        if let Some(first) = self.first_wait {
            return backoff(first, COMPARE_RETRY_MAX, in_a_row);
        }
        backoff(COMPARE_RETRY, COMPARE_RETRY_MAX, in_a_row)
    }
}

impl Work {
    /// Compares the checkout's files with its state, records what changed
    /// unreported, then catches up as a bind does. The checkout reports its
    /// call graph building from now until a comparison covers this request,
    /// so a query made right after a bind waits for it.
    pub(super) fn start_rescan(self: &Arc<Self>, requested: bool) {
        self.request_comparison(requested, None, false, true);
    }

    /// As [`Self::start_rescan`], for a watcher that lost events.
    pub(super) fn start_rescan_after_loss(self: &Arc<Self>) {
        self.checkout.note_unscoped_build_change();
        {
            // Under the lock that ends a comparison, so that one which began
            // before this loss does not take the mark back.
            let mut gap = self.gap_retry.lock();
            gap.lost = gap.request + 1;
            self.lost_changes.store(true, Ordering::Release);
        }
        self.start_rescan(false);
    }

    /// Takes the mark of [`Self::start_rescan_after_loss`] back once the
    /// changes up to `request` are recorded.
    fn note_lost_changes_recorded(&self, gap: &GapRetry, request: u64) {
        if request >= gap.lost {
            self.lost_changes.store(false, Ordering::Release);
        }
    }

    /// As [`Self::start_rescan`], for the root's `configure`th configure.
    /// `coverage` is how the watcher covers the root now: it can make a
    /// comparison of every file unnecessary.
    pub(super) fn compare_for_configure(
        self: &Arc<Self>,
        configure: u64,
        coverage: Option<WatcherCoverage>,
    ) {
        {
            let mut gap = self.gap_retry.lock();
            gap.configure = gap.configure.max(Some(configure));
            gap.coverage = coverage;
        }
        self.request_comparison(true, None, false, false);
    }

    /// Whether the root's first `configures` configures have made their
    /// request, which is kept until a comparison covers it.
    pub(super) fn configures_have_asked(&self, configures: u64) -> bool {
        self.gap_retry.lock().configure >= Some(configures)
    }

    /// As [`Self::start_rescan`], and calls `done` once a comparison made
    /// after this request has succeeded or the checkout is gone.
    pub(super) fn request_gap_scan(self: &Arc<Self>, done: Done) {
        self.request_comparison(false, Some(done), false, true);
    }

    /// As [`Self::start_rescan`], for a change that was reported but could
    /// not be recorded: until a comparison finds it, no plane is ready.
    pub(super) fn compare_after_failed_recording(self: &Arc<Self>) {
        self.request_comparison(false, None, true, true);
    }

    fn request_comparison(
        self: &Arc<Self>,
        requested: bool,
        done: Option<Done>,
        missed: bool,
        whole: bool,
    ) {
        {
            let mut gap = self.gap_retry.lock();
            if self.stopped.load(Ordering::Acquire) {
                drop(gap);
                if let Some(done) = done {
                    done(true);
                }
                return;
            }
            // A bind or a new watcher starts at once. Lost events can repeat
            // many times a second, so they wait their turn.
            if requested || done.is_some() {
                gap.retry.at = None;
                gap.retry.timer = None;
            }
            gap.request += 1;
            gap.requested |= requested;
            let request = gap.request;
            if whole {
                gap.whole = request;
            }
            gap.done.extend(done.map(|done| (request, done)));
            if missed {
                self.checkout.note_uncompared(None);
            }
            if !gap.failed {
                self.begin_comparing();
            }
        }
        if whole {
            self.stop_waiting_for_cookie();
        }
        self.resume_comparison();
    }

    /// Resolves what a comparison found, as a bind does when one `requested`
    /// it.
    pub(super) fn catch_up_after_comparing(self: &Arc<Self>, requested: bool) {
        if requested {
            self.catch_up_after_bind();
        } else {
            self.catch_up(Publish::WhenMany, false);
        }
    }

    fn begin_comparing(&self) {
        if !self.rescanning.swap(true, Ordering::AcqRel) {
            self.checkout.begin_rescan();
        }
    }

    fn end_comparing(&self) {
        self.checkout.end_rescan();
        self.rescanning.store(false, Ordering::Release);
        self.checkout.notify_readiness_change();
    }

    pub(super) fn complete_stopped_gap(&self) {
        // A checkout that no longer serves views cannot hold up the root's
        // gap scan. Take the callbacks once, then run them outside the lock.
        let gap = std::mem::take(&mut *self.gap_retry.lock());
        self.lost_changes.store(false, Ordering::Release);
        for (_, done) in gap.done {
            done(true);
        }
    }

    /// [`Self::resume_comparison`] for a bind or an exact reader, which shows
    /// that the root is bound again.
    pub(super) fn resume_refused_comparison(self: &Arc<Self>) {
        {
            let mut gap = self.gap_retry.lock();
            if gap.refused {
                gap.retry.at = None;
                gap.retry.timer = None;
            }
        }
        self.resume_comparison();
    }

    /// Runs the comparison a request still waits for, now or when its wait
    /// ends. Does nothing while one runs or when no request is open.
    pub(super) fn resume_comparison(self: &Arc<Self>) {
        let request = {
            let mut gap = self.gap_retry.lock();
            if self.stopped.load(Ordering::Acquire) {
                drop(gap);
                self.complete_stopped_gap();
                return;
            }
            if gap.running || !gap.owed() || gap.waiting_for_build == Some(gap.request) {
                return;
            }
            if let Some(at) = gap.retry.at.filter(|at| Instant::now() < *at) {
                self.arm_comparison(&mut gap, at);
                return;
            }
            gap.retry.at = None;
            gap.retry.timer = None;
            gap.refused = false;
            gap.running = true;
            self.begin_comparing();
            gap.request
        };
        // An executor refusal drops the attempt without running it. Let the
        // executor decide again when the retry runs instead of scanning now.
        let attempt = GapAttempt {
            work: Arc::clone(self),
            request,
            outcome: GapOutcome::Refused,
        };
        self.runner.run(RESCAN_REQUEST, Pool::Refresh, move || {
            // A folder closed while this waited for a place is compared when
            // it is bound again. Dropping the attempt keeps the request.
            if !crate::executor::current_job_root_unbound() {
                attempt.run();
            }
        });
    }

    /// Returns whether a timer now waits for `at`.
    fn arm_comparison(self: &Arc<Self>, gap: &mut GapRetry, at: Instant) -> bool {
        if gap.retry.timer.is_none() {
            gap.retry.timer = self.checkout_retry_timer(at, |work| {
                {
                    let mut gap = work.gap_retry.lock();
                    gap.retry.timer.take();
                    gap.retry.at = None;
                }
                work.resume_comparison();
            });
        }
        gap.retry.timer.is_some()
    }

    /// Leaves the comparison to the end of the build that is running, if one
    /// is. `compared` says that one was already made during the build.
    fn defer_gap_scan_for_build(self: &Arc<Self>, request: u64, compared: bool) -> bool {
        let mut gap = self.gap_retry.lock();
        let work = Arc::downgrade(self);
        if !self.checkout.defer_while_building(move || {
            if let Some(work) = work.upgrade() {
                work.gap_retry.lock().waiting_for_build = None;
                work.resume_comparison();
            }
        }) {
            return false;
        }
        gap.running = false;
        gap.waiting_for_build = Some(request);
        if compared {
            // Another comparison follows only because the build may publish
            // what the files were before this scan. What this one found is
            // recorded, so answers have it already.
            self.note_lost_changes_recorded(&gap, request);
            if gap.request == request {
                self.end_comparing();
            }
        }
        true
    }

    fn complete_comparison(self: &Arc<Self>, request: u64, outcome: GapOutcome) {
        if matches!(outcome, GapOutcome::WaitingForBuild) {
            // The end of the build may already have started the next attempt.
            return;
        }
        let mut gap = self.gap_retry.lock();
        gap.running = false;
        if self.stopped.load(Ordering::Acquire) {
            drop(gap);
            self.complete_stopped_gap();
            return;
        }
        let mut finished = Vec::new();
        // While a comparison is open the checkout reports its call graph
        // building and its TODO markers unreadable. A build that ends
        // meanwhile announces its result in that state, so whatever closes
        // the comparison announces the status again.
        let mut report = false;
        match outcome {
            GapOutcome::Compared { covers, by_watcher } => {
                if covers {
                    gap.covered = request;
                    self.note_lost_changes_recorded(&gap, request);
                }
                let covered = gap.covered;
                gap.retry = BuildRetry::default();
                gap.failed = false;
                let (ready, open) = std::mem::take(&mut gap.done)
                    .into_iter()
                    .partition(|(asked, _)| *asked <= covered);
                finished = ready;
                gap.done = open;
                if gap.owed() {
                    // Repeat at once the first time. A flood of lost events
                    // would otherwise keep the scan running without a pause.
                    // Binds that keep coming cost no scan when the watcher
                    // covers them, so they need no pause.
                    gap.unfinished += u32::from(!by_watcher);
                    if !by_watcher && gap.unfinished > 1 {
                        let wait = gap.wait(gap.unfinished - 1).min(COMPARE_REPEAT_MAX);
                        gap.retry.at = Some(Instant::now() + wait);
                        self.checkout.note_uncompared(None);
                    }
                } else {
                    gap.unfinished = 0;
                    gap.requested = false;
                    self.checkout.note_compared();
                    self.end_comparing();
                    report = true;
                }
            }
            GapOutcome::Refused => {
                gap.unfinished += 1;
                gap.refused = true;
                gap.retry.at = Some(Instant::now() + gap.wait(gap.unfinished));
                self.end_comparing();
                report = true;
            }
            GapOutcome::WaitingForBuild => {}
            GapOutcome::Failed(error) => {
                gap.retry.in_a_row = gap.retry.in_a_row.saturating_add(1);
                let wait = gap.wait(gap.retry.in_a_row);
                let at = Instant::now() + wait;
                gap.retry.at = Some(at);
                gap.failed =
                    gap.retry.in_a_row >= COMPARE_TRIES || !self.arm_comparison(&mut gap, at);
                crate::slog_warn!(
                    "data layer could not compare {} with its files ({}): {error}",
                    self.checkout.root().display(),
                    if gap.failed {
                        "gave up until it is asked again".to_string()
                    } else {
                        format!("checking again in {} s", wait.as_secs())
                    }
                );
                report = true;
                if gap.failed {
                    self.checkout.note_uncompared(Some(&error));
                    self.end_comparing();
                } else {
                    self.checkout.note_uncompared(None);
                }
            }
        }
        let resume = !gap.failed;
        drop(gap);
        for (_, done) in finished {
            done(true);
        }
        if report {
            self.notify_status_change();
            self.documents_changed();
        }
        if resume {
            self.resume_comparison();
        }
    }
}

enum GapOutcome {
    Failed(DataError),
    /// The executor did not run the scan, or cancelled it: the root is
    /// unbound.
    Refused,
    WaitingForBuild,
    /// The scan succeeded. It doesn't cover its request when a build that
    /// scanned the files earlier published while it ran.
    Compared {
        covers: bool,
        /// The watcher proved most files unchanged, so none of them was read.
        by_watcher: bool,
    },
}

pub(super) struct GapAttempt {
    pub(super) work: Arc<Work>,
    request: u64,
    outcome: GapOutcome,
}

impl GapAttempt {
    /// Covers the requests up to `request`, made before the attempt goes on.
    pub(super) fn cover(&mut self, request: u64) {
        self.request = request;
    }

    /// Notes that the watcher and the few paths it does not report covered
    /// the requests.
    pub(super) fn covered_by_watcher(&mut self) {
        self.outcome = GapOutcome::Compared {
            covers: true,
            by_watcher: true,
        };
    }

    fn run(mut self) {
        let work = Arc::clone(&self.work);
        if work.stopped.load(Ordering::Acquire) {
            return;
        }
        // A build that scanned before the change may still publish without
        // it, and before the first publication there is nothing to compare
        // with. Its reservation wakes the comparison when it is released.
        let building = work.checkout.is_building();
        // Changes the watcher lost are looked for at once all the same: a
        // build can take minutes, and nothing else finds them. Whoever waits
        // for its end still gets the comparison made then.
        let lost = work.lost_changes.load(Ordering::Acquire);
        let hold =
            (!lost && !work.gap_retry.lock().done.is_empty()) || work.checkout.view().is_none();
        if hold && work.defer_gap_scan_for_build(self.request, false) {
            self.outcome = GapOutcome::WaitingForBuild;
            return;
        }
        if building {
            self.compare_every_file();
        } else {
            self.compare_what_the_watcher_leaves();
        }
    }

    /// Scans the whole checkout.
    pub(super) fn compare_every_file(mut self) {
        let work = Arc::clone(&self.work);
        if work.stopped.load(Ordering::Acquire) {
            return;
        }
        let building = work.checkout.is_building();
        let started = Instant::now();
        let proof = work.begin_proof();
        self.cover(work.gap_retry.lock().request);
        // Left in place if the scan panics.
        self.outcome =
            GapOutcome::Failed(DataError::Scan("the scan stopped unexpectedly".to_string()));
        self.outcome = match scan_watcher_gap(&work.checkout) {
            Ok(_) if building && work.defer_gap_scan_for_build(self.request, true) => {
                GapOutcome::WaitingForBuild
            }
            Ok(_) => {
                if !building {
                    work.note_scanned(started);
                    work.end_proof(proof);
                }
                GapOutcome::Compared {
                    covers: !building,
                    by_watcher: false,
                }
            }
            Err(DataError::Cancelled) => GapOutcome::Refused,
            Err(_) if crate::executor::current_job_cancelled() => GapOutcome::Refused,
            Err(error) => GapOutcome::Failed(error),
        };
        if let Some(settle) = &work.settle {
            settle.note_change();
        }
        let requested = work.gap_retry.lock().requested;
        work.catch_up_after_comparing(requested);
    }
}

impl Drop for GapAttempt {
    fn drop(&mut self) {
        let outcome = std::mem::replace(&mut self.outcome, GapOutcome::Refused);
        self.work.complete_comparison(self.request, outcome);
    }
}

fn scan_watcher_gap(checkout: &Checkout) -> Result<usize, DataError> {
    #[cfg(test)]
    tests::before_scan(checkout.root())?;
    let compared = checkout.rescan();
    #[cfg(test)]
    tests::after_scan(checkout.root());
    compared
}

#[cfg(test)]
mod tests;
#[cfg(test)]
pub(super) use tests::before_recording;

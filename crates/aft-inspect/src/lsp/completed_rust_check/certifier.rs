//! Certify a completed rust-analyzer check without holding the caller's lock.
//!
//! Certifying a check fingerprints the Rust inputs as they are when the check
//! ends and compares them with the fingerprint taken when it began. On a large
//! workspace that means seconds of tool-version probes, manifest parsing and
//! file hashing. The language-server manager therefore records a [`Ticket`]
//! when a check ends and hands it to this worker; it applies the result under
//! its lock once the capture has finished. Each server's cache owns one worker
//! thread at most, which also captures the fingerprint at each check's BEGIN.

use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

/// How long one capture on the certification worker may take.
pub(crate) const CERTIFY_BUDGET: Duration = Duration::from_secs(30);

/// Run on the worker after a ticket's capture finished, so the owner can take
/// the manager lock and apply the result without waiting for another event.
pub(crate) type Notify = Arc<dyn Fn() + Send + Sync>;

/// Why a server's Rust diagnostics are not current while its ended check is
/// being certified. Cargo has finished; its inputs are still being verified.
/// No reason text describes that state yet, so this returns the generic
/// still-running reason, which the scoped sweep reports as still checking.
pub(crate) fn pending_reason() -> &'static str {
    crate::inspect::diagnostics_category::RUST_CHECK_RUNNING_REASON
}

/// The fingerprint a check's certification compares against: taken at BEGIN,
/// either already (`Ready`) or by the worker for the BEGIN with that
/// generation (`Worker`).
pub(super) enum Seed {
    Ready(Fingerprint),
    Worker(u64),
}

/// Everything certifying one ended check needs, copied from the cache when the
/// check ended, so the capture runs without access to the cache.
pub(crate) struct Ticket {
    pub(super) generation: u64,
    pub(super) seed: Option<Seed>,
    pub(super) root: PathBuf,
    pub(super) checkout: PathBuf,
    pub(super) runtime: Runtime,
    pub(super) began: Option<SystemTime>,
    pub(super) reports: BTreeMap<PathBuf, Vec<StoredDiagnostic>>,
    pub(super) duration_seconds: u64,
    pub(super) captured_before_spawn: bool,
    pub(super) require_exact_expanded_match: bool,
    pub(super) deadline: Instant,
    pub(super) notify: Option<Notify>,
    #[cfg(test)]
    pub(super) hook: Option<Arc<super::test_hook::CertifyHook>>,
}

impl Ticket {
    /// Compare the inputs now with the BEGIN fingerprint `pending`, add the
    /// inputs build scripts declared, and fingerprint the expanded set. Returns
    /// the record to save, or `None` when the check cannot be certified.
    pub(super) fn certify(&self, pending: Fingerprint) -> Option<SavedCheck> {
        #[cfg(test)]
        let deadline = match self.hook.as_deref() {
            Some(hook) => {
                let deadline = hook.enter(self.deadline);
                if hook.fail {
                    return None;
                }
                deadline
            }
            None => self.deadline,
        };
        #[cfg(not(test))]
        let deadline = self.deadline;
        let end = if self.require_exact_expanded_match {
            // The expanded digest must match the pre-spawn digest anyway.
            // Discover build inputs from that snapshot to avoid probing both
            // tool versions twice under the same completion deadline.
            None
        } else {
            let Some(current) = self
                .runtime
                .capture(&self.root, Some(&pending), deadline, None)
            else {
                #[cfg(feature = "test-hooks")]
                trace::record(
                    &self.root,
                    format_args!("check refused: no end fingerprint"),
                );
                return None;
            };
            #[cfg(feature = "test-hooks")]
            trace::record(
                &self.root,
                format_args!(
                    "fingerprint comparison: begin={} end={} matched={}",
                    pending.digest,
                    current.digest,
                    pending.digest == current.digest,
                ),
            );
            if current.digest != pending.digest {
                #[cfg(feature = "test-hooks")]
                trace::record(&self.root, format_args!("check refused: inputs changed"));
                return None;
            }
            Some(current)
        };
        let Some((build_inputs, env_keys)) =
            self.runtime
                .build_inputs(&self.root, end.as_ref().unwrap_or(&pending), deadline)
        else {
            #[cfg(feature = "test-hooks")]
            trace::record(
                &self.root,
                format_args!("check refused: build-script inputs unavailable"),
            );
            return None;
        };
        if self.captured_before_spawn {
            // Newly discovered build-script inputs were not in the pre-spawn
            // snapshot. They must predate the run, rather than certify bytes
            // changed after the compiler might already have read them.
            let cutoff = self
                .began
                .and_then(|begin| begin.checked_sub(CHECK_BEGIN_TIMESTAMP_MARGIN))
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|time| time.as_nanos())?;
            for input in &build_inputs {
                let input = canonical(input)?;
                if pending.files.contains_key(&input) {
                    continue;
                }
                let metadata = fs::metadata(input).ok().and_then(|meta| stamp(&meta))?;
                if metadata.modified >= cutoff {
                    return None;
                }
                if metadata.changed.is_none_or(|(s, ns)| {
                    s < 0 || (s as u128 * 1_000_000_000 + ns as u128) >= cutoff
                }) {
                    return None;
                }
            }
        }
        let pre_spawn_digest = self
            .require_exact_expanded_match
            .then(|| pending.digest.clone());
        let mut current = end.unwrap_or(pending);
        current.extra_inputs.extend(build_inputs);
        current.extra_env_keys.extend(env_keys);
        current.extra_env_keys.sort();
        current.extra_env_keys.dedup();
        current.extra_inputs.sort();
        current.extra_inputs.dedup();
        let Some(current) = self.runtime.capture(
            &self.root,
            Some(&current),
            deadline,
            if self.captured_before_spawn {
                None
            } else {
                self.began
            },
        ) else {
            #[cfg(feature = "test-hooks")]
            trace::record(
                &self.root,
                format_args!("check refused: expanded fingerprint unavailable"),
            );
            return None;
        };
        if let Some(_begin) = pre_spawn_digest.filter(|digest| *digest != current.digest) {
            #[cfg(feature = "test-hooks")]
            trace::record(
                &self.root,
                format_args!(
                    "check refused: expanded fingerprint {} differs from begin {_begin}",
                    current.digest,
                ),
            );
            return None;
        }
        #[cfg(feature = "test-hooks")]
        trace::record(&self.root, format_args!("check certified"));
        Some(SavedCheck {
            schema: RECORD_SCHEMA,
            root: self.root.clone(),
            checkout: self.checkout.clone(),
            fingerprint: current,
            diagnostics: self.reports.clone(),
            completed_seconds: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            duration_seconds: self.duration_seconds,
        })
    }
}

/// The capture of the fingerprint at a check's BEGIN. Only Unix captures one
/// after the server started; Windows reuses the snapshot taken before. Its
/// deadline starts when the worker starts it, not when it was queued: a
/// capture queued behind another one must not lose its budget waiting.
#[cfg_attr(not(unix), allow(dead_code))]
pub(super) struct SeedJob {
    pub(super) generation: u64,
    pub(super) root: PathBuf,
    pub(super) runtime: Runtime,
    pub(super) previous: Option<Arc<SavedCheck>>,
    pub(super) began: SystemTime,
}

#[derive(Default)]
struct WorkerState {
    running: bool,
    seed_job: Option<SeedJob>,
    ticket: Option<Ticket>,
    /// The latest BEGIN fingerprint, with the generation of its BEGIN.
    seed: Option<(u64, Option<Fingerprint>)>,
    /// The latest finished certification, with its ticket's generation.
    result: Option<(u64, Option<SavedCheck>)>,
}

#[derive(Default)]
struct Shared {
    state: parking_lot::Mutex<WorkerState>,
    /// The cache's current generation. A queued ticket with an older one was
    /// superseded before it started, and its capture is skipped.
    generation: AtomicU64,
    /// The BEGIN whose fingerprint is still wanted; 0 when none is. A newer
    /// BEGIN or an abort makes a queued BEGIN capture pointless.
    wanted_seed: AtomicU64,
}

/// One cache's certification worker. Jobs wait in single slots: a newer BEGIN
/// replaces a BEGIN capture that has not started, and a newer ticket a ticket
/// that has not started. BEGIN captures run first, because a waiting ticket
/// needs its BEGIN fingerprint.
#[derive(Default)]
pub(super) struct Certifier(Arc<Shared>);

impl Certifier {
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(super) fn seed(&self, job: SeedJob) {
        self.0.wanted_seed.store(job.generation, Ordering::SeqCst);
        {
            let mut state = self.0.state.lock();
            state.seed = None;
            state.seed_job = Some(job);
        }
        ensure_running(&self.0);
    }

    pub(super) fn certify(&self, ticket: Ticket) {
        {
            let mut state = self.0.state.lock();
            state.result = None;
            state.ticket = Some(ticket);
        }
        ensure_running(&self.0);
    }

    /// Record the cache's generation, so queued work it superseded is skipped.
    pub(super) fn set_generation(&self, generation: u64) {
        self.0.generation.store(generation, Ordering::SeqCst);
    }

    /// No BEGIN fingerprint is wanted any more.
    pub(super) fn forget_seed(&self) {
        self.0.wanted_seed.store(0, Ordering::SeqCst);
    }

    pub(super) fn take_result(&self) -> Option<(u64, Option<SavedCheck>)> {
        self.0.state.lock().result.take()
    }

    pub(super) fn has_result(&self) -> bool {
        self.0.state.lock().result.is_some()
    }

    /// Whether the worker has stopped with no job left to run.
    #[cfg(test)]
    pub(super) fn idle(&self) -> bool {
        let state = self.0.state.lock();
        !state.running && state.seed_job.is_none() && state.ticket.is_none()
    }
}

/// Start a worker thread unless one is running.
fn ensure_running(shared: &Arc<Shared>) {
    {
        let mut state = shared.state.lock();
        if state.running {
            return;
        }
        state.running = true;
    }
    let worker = Arc::clone(shared);
    let spawned = std::thread::Builder::new()
        .name("aft-rust-check-certify".into())
        .spawn(move || run(worker));
    if spawned.is_err() {
        // Without a worker nothing can be certified: report every queued
        // ticket as refused rather than leave it pending.
        let mut state = shared.state.lock();
        state.running = false;
        state.seed_job = None;
        if let Some(ticket) = state.ticket.take() {
            state.result = Some((ticket.generation, None));
        }
    }
}

enum Job {
    Seed(SeedJob),
    Certify(Box<Ticket>, Option<Fingerprint>),
}

/// If a capture panics, record the ticket it was certifying as refused at
/// once, so the check does not wait for the ticket to expire, and start a
/// new worker for the jobs still queued.
struct RunningGuard {
    shared: Arc<Shared>,
    in_flight: Option<(u64, Option<Notify>)>,
}

impl Drop for RunningGuard {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let queued = {
            let mut state = self.shared.state.lock();
            state.running = false;
            if let Some((generation, _)) = &self.in_flight {
                state.result = Some((*generation, None));
            }
            state.seed_job.is_some() || state.ticket.is_some()
        };
        if let Some((_, Some(notify))) = &self.in_flight {
            notify();
        }
        if queued {
            ensure_running(&self.shared);
        }
    }
}

fn run(shared: Arc<Shared>) {
    let mut guard = RunningGuard {
        shared: Arc::clone(&shared),
        in_flight: None,
    };
    loop {
        let job = {
            let mut state = shared.state.lock();
            loop {
                if let Some(job) = state.seed_job.take() {
                    if job.generation == shared.wanted_seed.load(Ordering::SeqCst) {
                        break Job::Seed(job);
                    }
                    continue;
                }
                if let Some(mut ticket) = state.ticket.take() {
                    if ticket.generation != shared.generation.load(Ordering::SeqCst) {
                        // A newer BEGIN, END or abort superseded it while it
                        // waited; its result would be dropped anyway.
                        continue;
                    }
                    let pending = match ticket.seed.take() {
                        Some(Seed::Ready(fingerprint)) => Some(fingerprint),
                        // A BEGIN capture queued after this ticket's own
                        // replaced it; that newer BEGIN also supersedes the
                        // ticket.
                        Some(Seed::Worker(generation)) => match state.seed {
                            Some((seeded, _)) if seeded == generation => {
                                state.seed.take().and_then(|(_, fingerprint)| fingerprint)
                            }
                            _ => None,
                        },
                        None => None,
                    };
                    break Job::Certify(Box::new(ticket), pending);
                }
                state.running = false;
                return;
            }
        };
        match job {
            Job::Seed(job) => {
                let fingerprint = job.runtime.capture(
                    &job.root,
                    job.previous.as_ref().map(|saved| &saved.fingerprint),
                    Instant::now() + CERTIFY_BUDGET,
                    Some(job.began),
                );
                #[cfg(feature = "test-hooks")]
                trace::record(
                    &job.root,
                    format_args!(
                        "begin fingerprint pending={:?} prior_record={}",
                        fingerprint.as_ref().map(|fingerprint| &fingerprint.digest),
                        job.previous.is_some(),
                    ),
                );
                shared.state.lock().seed = Some((job.generation, fingerprint));
            }
            Job::Certify(ticket, pending) => {
                guard.in_flight = Some((ticket.generation, ticket.notify.clone()));
                let outcome = match pending {
                    Some(pending) => ticket.certify(pending),
                    None => {
                        #[cfg(feature = "test-hooks")]
                        trace::record(
                            &ticket.root,
                            format_args!("check refused: no begin fingerprint"),
                        );
                        None
                    }
                };
                guard.in_flight = None;
                shared.state.lock().result = Some((ticket.generation, outcome));
                if let Some(notify) = &ticket.notify {
                    notify();
                }
            }
        }
    }
}

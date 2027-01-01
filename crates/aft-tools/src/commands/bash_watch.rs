//! `bash_watch`, served by the module itself.
//!
//! The OpenCode and Pi plugins implement `bash_watch` in their own process:
//! they poll `bash_status` and scan the task's output. A consumer that builds
//! its tool surface from AFT's catalog (Broca) has no such loop, so the
//! catalog's `worker` preset serves this module-side tool instead, with the
//! same arguments and the same semantics the plugin tool has.
//!
//! The wait never holds an executor worker: the executor job only validates
//! the call and returns a deferred response. A dedicated thread then waits on
//! the task's registry, which is shared and thread-safe, and the transport
//! loop picks up its result. A cancelled call or a module drain cancels that
//! thread through the job's cancellation.

pub mod restart;

use std::sync::atomic::{AtomicBool, Ordering};

pub(crate) mod capture;
use std::sync::{mpsc, Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{json, Value};

use crate::bash_background::persistence::{BgMode, TaskArtifact};
use crate::bash_background::registry::{BgTaskSnapshot, WaitCaptureStamp};
use crate::bash_background::{BgTaskRegistry, BgTaskStatus};
use crate::commands::bash_orchestrate::{
    format_wait_limit, kill_deadline_sentence, worker_kill_deadline_within_handoff_margin,
};
use crate::commands::bash_status::{
    format_erased_task_message, format_unknown_polled_task_message,
};
use crate::commands::blocking_wait::ReplyBudget;
use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};
use crate::response_finalize::{DispatchOutcome, PendingResponse, PendingResponseSender};
use crate::task_watch_lines::EACH_LINE_NEEDS_BACKGROUND;

/// The wait a primary session gets when it passes no timeout.
pub const DEFAULT_PRIMARY_WATCH_TIMEOUT_MS: u64 = 30_000;
/// The largest timeout a worker may pass.
pub(crate) const MAX_WATCH_TIMEOUT_MS: u64 = 1_800_000;
/// How much recent output a regex watch keeps for matching across reads.
const REGEX_SCAN_WINDOW_BYTES: usize = 64 * 1024;
/// Bytes kept before a trimmed regex window as context only. `^`, `\b` and
/// `\B` look back one character, and a UTF-8 character is at most 4 bytes.
const REGEX_SCAN_CONTEXT_BYTES: usize = 4;
/// Added to an exited task's no-match result when a regex scan had to drop
/// older output from its window, so the non-match is not a complete answer.
/// Literal patterns never set it: their kept tail is exact.
const REGEX_WINDOW_SCAN_INCOMPLETE: &str = "No match found, but the scan is incomplete: a regex match longer than 64 KiB may have been missed. Literal patterns are always scanned in full.";
const TERMINAL_SCAN_INCOMPLETE: &str = "The task already exited; the pattern scan is incomplete. Use a longer watch or paged raw output to inspect the remaining bytes.";
/// Added to an exited task's no-match result when the terminal cap removed
/// output the watch had not read, so a match there was not checked. It is
/// distinct from the regex-window sentence above.
const OUTPUT_DROPPED_SCAN_INCOMPLETE: &str = "Some output was dropped before this watch read it (the 100 MiB output limit); a match there was not checked.";
/// Most lines of a still-running command's output shown to a worker.
const WORKER_OUTPUT_TAIL_LINES: usize = 20;
const WORKER_OUTPUT_TAIL_BYTES: usize = 8 * 1024;
/// Output preview a watch result carries for a finished task.
const PREVIEW_BYTES: usize = crate::bash_background::output::RUNNING_OUTPUT_PREVIEW_BYTES;

#[doc(hidden)]
pub type WatchReplyTimingSink = Arc<OnceLock<WatchReplyTiming>>;

#[derive(Clone, Copy, Default)]
#[doc(hidden)]
pub struct WatchReplyTiming {
    recovery: Duration,
    scan: Duration,
    status: Duration,
    preview: Duration,
    format: Duration,
    last_park: Duration,
    last_park_overrun: Duration,
    last_status: Duration,
    settle: Duration,
}

impl WatchReplyTiming {
    pub fn append_log_fields(&self, line: &mut String) {
        use std::fmt::Write;
        let _ = write!(
            line,
            " recovery_ms={} scan_ms={} status_ms={} preview_ms={} format_ms={}",
            self.recovery.as_millis(),
            self.scan.as_millis(),
            self.status.as_millis(),
            self.preview.as_millis(),
            self.format.as_millis(),
        );
    }

    fn send(
        &self,
        tx: PendingResponseSender<Response>,
        response: Response,
        budget: ReplyBudget,
        worker_task_id: Option<&str>,
    ) {
        // Sending consumes the sender, which notifies the transport after enqueueing.
        let started = Instant::now();
        if tx.send(response).is_err() {
            return;
        }
        let enqueue_notify = started.elapsed();
        if let Some((task_id, late)) =
            worker_task_id.and_then(|id| budget.client_deadline_overrun().map(|late| (id, late)))
        {
            crate::slog_warn!(
                "bash_watch queued reply after client deadline: task_id={task_id:?} late_us={} recovery_us={} scan_us={} status_us={} last_park_us={} last_park_overrun_us={} last_status_us={} snapshot_us={} render_us={} settle_us={} enqueue_notify_us={}",
                late.as_micros(),
                self.recovery.as_micros(),
                self.scan.as_micros(),
                self.status.as_micros(),
                self.last_park.as_micros(),
                self.last_park_overrun.as_micros(),
                self.last_status.as_micros(),
                self.preview.as_micros(),
                self.format.as_micros(),
                self.settle.as_micros(),
                enqueue_notify.as_micros(),
            );
        }
    }
}

fn measure<T>(duration: &mut Duration, f: impl FnOnce() -> T) -> T {
    let started = Instant::now();
    let value = f();
    *duration += started.elapsed();
    value
}

#[derive(Debug, Default, Deserialize)]
struct BashWatchParams {
    #[serde(default)]
    deliver: Option<Value>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    pattern: Option<Value>,
    #[serde(default)]
    background: Option<Value>,
    #[serde(default)]
    timeout_ms: Option<Value>,
}

/// What the watch waits for besides the task's exit.
#[derive(Clone)]
enum WaitPattern {
    Substring(regex::bytes::Regex, usize),
    Regex(regex::bytes::Regex),
}

impl WaitPattern {
    fn regex(&self) -> &regex::bytes::Regex {
        match self {
            Self::Substring(regex, _) | Self::Regex(regex) => regex,
        }
    }

    /// Where the scan buffer may be cut so a match spanning two reads is
    /// still found: a substring keeps one byte less than its length, a regex
    /// keeps a 64 KB window.
    fn keep_from(&self, buffer_len: usize) -> usize {
        let keep = match self {
            Self::Substring(_, len) => len.saturating_sub(1),
            Self::Regex(_) => REGEX_SCAN_WINDOW_BYTES,
        };
        buffer_len.saturating_sub(keep)
    }
}

/// Why a watch ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WaitReason {
    Matched,
    Exited,
    Timeout,
}

struct Waited {
    reason: WaitReason,
    elapsed_ms: u64,
    limit_ms: u64,
    matched: Option<(String, u64, Option<&'static str>)>,
    masked_match: Option<String>,
    /// The task exited without a match, but the regex window dropped bytes.
    scan_incomplete: bool,
    read_failed: bool,
    /// The terminal cap removed output from the front of a capture before
    /// the watch had read it. Reported through `scan_incomplete` (for
    /// completeness) and `scan_incomplete_reason: "output_dropped"` in the
    /// JSON reply, with its own sentence in the text.
    output_skipped: bool,
}

fn wait_limit_outcome(
    limit_reached: bool,
    terminal: bool,
    worker: bool,
    kill_remaining: Option<Duration>,
) -> Option<WaitReason> {
    if terminal {
        Some(WaitReason::Exited)
    } else if limit_reached
        && !(worker && worker_kill_deadline_within_handoff_margin(kill_remaining))
    {
        Some(WaitReason::Timeout)
    } else {
        None
    }
}

/// One stream's scan state: bytes not yet ruled out, and where they start in
/// the stream.
#[derive(Default)]
struct StreamScan {
    buffer: Vec<u8>,
    base: u64,
    next: u64,
    has_more: bool,
    read_failed: bool,
    read_timed_out: bool,
    /// A regex match may depend on bytes past the page edge. Check it again
    /// once the next page arrives or the stream is known to end there.
    deferred: bool,
    /// A regex scan cut older bytes out of its window, so a match longer
    /// than the window could have been missed.
    dropped: bool,
    /// Leading buffer bytes that are context from before a trimmed window.
    /// The search starts after them, so the trimmed start never looks like
    /// the start of the output to `^`, `\b` or `\B`.
    search_from: usize,
    /// Bytes the terminal cap had removed from the front of the capture when
    /// `base` and `next` were set; they are offsets into that file.
    removed_prefix: u64,
    /// The cap removed bytes this scan had not read yet.
    skipped: bool,
}

impl StreamScan {
    /// Move the scan's offsets to the capture after `now` bytes in all have
    /// been cut from its front. Bytes the scan already holds stay in its window
    /// unless the cut removed them; if the cut also removed bytes it had not
    /// read, it starts over at the start of the file and records that output
    /// was skipped.
    fn rebase_after_cut(&mut self, now: u64) {
        let known = std::mem::replace(&mut self.removed_prefix, now);
        let next = self.next.saturating_add(known);
        if next < now {
            self.skipped = true;
            self.buffer.clear();
            self.search_from = 0;
            self.deferred = false;
            self.base = 0;
            self.next = 0;
            return;
        }
        let base = self.base.saturating_add(known);
        // Held bytes from before the new start of the file can no longer be
        // given an offset in it.
        let gone = usize::try_from(now.saturating_sub(base))
            .unwrap_or(usize::MAX)
            .min(self.buffer.len());
        self.buffer.drain(..gone);
        self.search_from = self.search_from.saturating_sub(gone);
        self.base = (base + gone as u64) - now;
        self.next = next - now;
    }
}

fn parse_params(req: &RawRequest) -> Result<BashWatchParams, String> {
    let raw = req
        .params
        .get("params")
        .cloned()
        .unwrap_or_else(|| req.params.clone());
    serde_json::from_value(raw).map_err(|error| format!("bash_watch: invalid params: {error}"))
}

fn parse_pattern(value: Option<&Value>) -> Result<Option<WaitPattern>, Response> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(text)) => {
            let regex = regex::bytes::Regex::new(&regex::escape(text))
                .expect("an escaped literal is a valid regex");
            Ok(Some(WaitPattern::Substring(regex, text.len())))
        }
        Some(Value::Object(object)) => match object.get("regex").and_then(Value::as_str) {
            Some(source) => regex::bytes::RegexBuilder::new(source)
                .multi_line(true)
                .build()
                .map(|regex| Some(WaitPattern::Regex(regex)))
                .map_err(|error| {
                    Response::error("", "invalid_request", format!("invalid_regex: {error}"))
                }),
            None => Err(Response::error(
                "",
                "invalid_request",
                "bash_watch: pattern must be a string or { regex: string }",
            )),
        },
        Some(_) => Err(Response::error(
            "",
            "invalid_request",
            "bash_watch: pattern must be a string or { regex: string }",
        )),
    }
}

fn with_id(mut response: Response, id: &str) -> Response {
    response.id = id.to_string();
    response
}

/// The wait this call gets, in milliseconds, or the refusal of its timeout.
///
/// A delegated worker cannot be woken once its turn ends, so without a timeout
/// it waits up to the worker wait limit (`bash.worker_wait_max_ms`), and an
/// explicit timeout cannot extend that wait beyond the configured limit. A primary
/// keeps the short default and clamps an explicit timeout to the
/// `bash.watch_sync_max_ms` cap. A worker's `background: true` keeps the async
/// request's meaning ("tell me when it's done") as a wait up to the worker
/// limit, exactly like the plugins when they turn a worker's async watch into
/// a sync one.
fn effective_wait_ms(
    params: &BashWatchParams,
    worker: bool,
    worker_limit_ms: u64,
    primary_cap_ms: u64,
    hints: crate::bash_background::BashHintNames,
) -> Result<u64, String> {
    let max = MAX_WATCH_TIMEOUT_MS;
    let timeout_arg = hints.timeout_ms;
    let requested = match &params.timeout_ms {
        None | Some(Value::Null) => None,
        Some(value) => {
            let parsed = value
                .as_u64()
                .or_else(|| {
                    value
                        .as_str()
                        .and_then(|raw| raw.trim().parse::<u64>().ok())
                })
                .filter(|ms| (1..=max).contains(ms));
            match parsed {
                Some(ms) => Some(ms),
                None if worker => {
                    return Err(format!("{timeout_arg} must be an integer from 1 to {max}"))
                }
                None => {
                    return Err(format!(
                        "{timeout_arg} must be an integer from 1 to {max}; omit it if you do not need a specific duration."
                    ))
                }
            }
        }
    };
    let background = params
        .background
        .as_ref()
        .and_then(crate::subc_translate::model_boolean)
        .unwrap_or(false);
    Ok(if worker && background {
        worker_limit_ms
    } else if worker {
        requested.unwrap_or(worker_limit_ms).min(worker_limit_ms)
    } else {
        requested
            .unwrap_or(DEFAULT_PRIMARY_WATCH_TIMEOUT_MS)
            .min(primary_cap_ms)
    })
}

/// Delay before the next look at the task, never past the deadline. The first
/// seconds look often so a short command or a quick pattern is seen at once;
/// later the interval grows. Mirrors `watchPollDelayMs` in the plugins.
fn poll_delay(elapsed: Duration) -> Duration {
    Duration::from_millis(match elapsed.as_millis() {
        0..=4_999 => 100,
        5_000..=29_999 => 250,
        30_000..=119_999 => 500,
        _ => 1_000,
    })
}

/// Validates a `bash_watch` call and defers its wait to a dedicated thread.
///
/// The module always waits synchronously: a catalog consumer has no channel
/// that would deliver an async watch's notification, so `background` only
/// changes how long a worker waits (see [`effective_wait_ms`]).
pub fn handle_deferred(req: &RawRequest, ctx: Arc<AppContext>) -> DispatchOutcome {
    let budget = ReplyBudget::from_envelope(Instant::now(), &req.params);
    handle_deferred_with_budget(req, ctx, budget)
}

pub(crate) fn handle_deferred_with_budget(
    req: &RawRequest,
    ctx: Arc<AppContext>,
    budget: ReplyBudget,
) -> DispatchOutcome {
    handle_deferred_with_observation_only(req, ctx, budget, false)
}

/// An observation-only transport may wait on output, but cannot renew, recover,
/// or otherwise change the task that produced it. The flag is not a tool argument.
pub fn handle_deferred_with_observation_only(
    req: &RawRequest,
    ctx: Arc<AppContext>,
    budget: ReplyBudget,
    observation_only: bool,
) -> DispatchOutcome {
    handle_deferred_yieldable(req, ctx, budget, observation_only, None, None)
}

/// Asks a waiting watch to end now, with what it has seen so far, exactly as
/// when its time limit passes. A session runner hands a call back this way
/// when a person sends a message while the watch waits; the watched task is
/// left running.
#[derive(Default)]
pub struct YieldSignal {
    requested: AtomicBool,
    waiter: std::sync::Mutex<YieldWaiter>,
    restart: std::sync::Mutex<restart::WatchRestart>,
    route: restart::RouteHold,
    stop_state: std::sync::atomic::AtomicU8,
    finished: tokio::sync::Notify,
}

const WATCH_ACTIVE: u8 = 0;
const WATCH_STOPPING: u8 = 1;
const WATCH_ENDED: u8 = 2;

struct WatchExit(Arc<YieldSignal>);

impl Drop for WatchExit {
    fn drop(&mut self) {
        self.0.mark_finished();
    }
}

#[derive(Default)]
struct YieldWaiter {
    generation: u64,
    cancellation: Option<crate::executor::JobCancellation>,
}

struct YieldWaitRegistration<'a> {
    signal: &'a YieldSignal,
    generation: u64,
}

impl Drop for YieldWaitRegistration<'_> {
    fn drop(&mut self) {
        let mut waiter = self.signal.waiter.lock().unwrap();
        // A replaced waiter must not unregister its successor.
        if waiter.generation == self.generation {
            waiter.cancellation = None;
        }
    }
}

impl YieldSignal {
    pub fn stop_for_session(&self) -> bool {
        if self
            .stop_state
            .compare_exchange(
                WATCH_ACTIVE,
                WATCH_STOPPING,
                Ordering::SeqCst,
                Ordering::SeqCst,
            )
            .is_err()
        {
            return false;
        }
        self.request();
        if let Some(cancellation) = &self.waiter.lock().unwrap().cancellation {
            cancellation.request_cancel();
        }
        true
    }

    fn stop_requested(&self) -> bool {
        self.stop_state.load(Ordering::SeqCst) == WATCH_STOPPING
    }

    pub fn mark_finished(&self) {
        self.stop_state.store(WATCH_ENDED, Ordering::SeqCst);
        self.finished.notify_waiters();
    }

    pub fn is_finished(&self) -> bool {
        self.stop_state.load(Ordering::SeqCst) == WATCH_ENDED
    }

    pub async fn wait_until_finished(&self) {
        let finished = self.finished.notified();
        tokio::pin!(finished);
        finished.as_mut().enable();
        if !self.is_finished() {
            finished.await;
        }
    }

    /// Ask the watch to end. False when it was already asked.
    pub fn request(&self) -> bool {
        if self.requested.swap(true, Ordering::SeqCst) {
            return false;
        }
        let waiter = self.waiter.lock().unwrap();
        if let Some(cancellation) = &waiter.cancellation {
            cancellation.wake_waiters();
        }
        true
    }

    pub(crate) fn requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    fn register_waiter(
        &self,
        cancellation: &crate::executor::JobCancellation,
    ) -> YieldWaitRegistration<'_> {
        let mut waiter = self.waiter.lock().unwrap();
        waiter.generation = waiter.generation.wrapping_add(1);
        waiter.cancellation = Some(cancellation.clone());
        if self.stop_requested() {
            cancellation.request_cancel();
        }
        YieldWaitRegistration {
            signal: self,
            generation: waiter.generation,
        }
    }
}

/// [`handle_deferred_with_observation_only`] for a watch that `yield_signal`
/// can end early. The watch thread holds the signal until it ends.
pub fn handle_deferred_yieldable(
    req: &RawRequest,
    ctx: Arc<AppContext>,
    budget: ReplyBudget,
    observation_only: bool,
    yield_signal: Option<Arc<YieldSignal>>,
    timing_sink: Option<WatchReplyTimingSink>,
) -> DispatchOutcome {
    let watch_exit = yield_signal
        .as_ref()
        .map(|signal| WatchExit(signal.clone()));
    let id = req.id.clone();
    let params = match parse_params(req) {
        Ok(params) => params,
        Err(message) => {
            return DispatchOutcome::Immediate(Response::error(&id, "invalid_request", message))
        }
    };
    let hints = crate::bash_background::BashHintNames::CATALOG;
    let Some(task_id) = params.task_id.clone().filter(|task| !task.is_empty()) else {
        return DispatchOutcome::Immediate(Response::error(
            &id,
            "invalid_request",
            format!("bash_watch: missing {}", hints.task_id),
        ));
    };
    if params.deliver.is_some() {
        return DispatchOutcome::Immediate(Response::error(
            &id,
            "invalid_request",
            EACH_LINE_NEEDS_BACKGROUND,
        ));
    }
    let pattern = match parse_pattern(params.pattern.as_ref()) {
        Ok(pattern) => pattern,
        Err(response) => return DispatchOutcome::Immediate(with_id(response, &id)),
    };
    let worker = req.worker_session();
    let worker_limit_ms = crate::commands::bash_orchestrate::worker_wait_max_ms(&ctx);
    let primary_cap_ms = ctx.config().bash.watch_sync_max_ms;
    let wait_cap_ms = if worker {
        crate::commands::blocking_wait::clamp_worker_wait_ms(worker_limit_ms)
    } else {
        worker_limit_ms
    };
    let limit_ms = match effective_wait_ms(&params, worker, wait_cap_ms, primary_cap_ms, hints) {
        Ok(limit) => limit,
        Err(message) => {
            return DispatchOutcome::Immediate(Response::error(&id, "invalid_request", message))
        }
    };
    let (budget, limit_ms) = yield_signal
        .as_ref()
        .and_then(|signal| restart::watch_resume_timing(signal))
        .unwrap_or((budget, limit_ms));
    let session = req.session().to_string();
    let shell_tool = req.host_tool_names().shell().to_string();
    let registry = ctx.bash_background().clone();
    let storage_dir = crate::bash_background::task_storage_dir(&ctx);
    let task_id = registry.resolve_task_reference(&task_id, req.session(), &storage_dir);
    let erased = if observation_only {
        registry.observed_erased_watch_reference(&task_id)
    } else {
        registry.has_erased_watch_reference(&task_id)
    };
    if erased {
        return DispatchOutcome::Immediate(Response::error(
            &id,
            "task_erased",
            format_erased_task_message(&task_id),
        ));
    }
    let project_root = ctx.config().project_root.clone();
    let principal = crate::sandbox_spawn::current_authenticated_principal();
    let harness = crate::bash_background::route_harness()
        .or_else(|| ctx.config().harness.clone())
        .map(|harness| harness.storage_segment());
    let cancellation = crate::executor::current_job_cancellation()
        .unwrap_or_else(crate::executor::JobCancellation::new);
    let worker_cancellation = cancellation.clone();
    let (tx, rx) = crate::response_finalize::pending_response_channel();
    let thread_id = id.clone();
    let ask_route = crate::access_policy::capture_ask_route();
    let grant_scope = crate::access_policy::current_scope();
    let restart_wait = yield_signal.as_ref().map(|_| {
        restart::WatchWait::new(Arc::clone(&ctx), req.clone(), budget, limit_ms)
            .with_observation_only(observation_only)
    });
    let capture = crate::capture::current();
    let last_look = LastLook::default();
    let interrupted = RestartedWatch {
        capture: capture.clone(),
        last_look: last_look.clone(),
        job: WatchJob {
            registry: registry.clone(),
            task_id: task_id.clone(),
            session: session.clone(),
            pattern: pattern.clone(),
            limit_ms,
            worker,
            hints,
            worker_limit_ms,
            primary_cap_ms,
            budget,
            observation_only,
            storage_dir: storage_dir.clone(),
            project_root: project_root.clone(),
            yield_signal: None,
        },
    };
    let interrupted_id = id.clone();
    let reply_availability = crate::tool_gate::ReplyToolAvailability::current();
    let thread_availability = reply_availability.clone();
    let shutdown_availability = reply_availability.clone();
    if let Err(error) = crate::bash_background::worker_thread::spawn(
        crate::bash_background::worker_thread::Worker::Watch,
        move || {
            let _availability = thread_availability.as_ref().map(|tools| tools.enter());
            let _watch_exit = watch_exit;
            let _ask_route = ask_route.install();
            let _grant_scope = crate::access_policy::scope_guard(grant_scope);
            crate::sandbox_spawn::with_authenticated_principal(principal, || {
                let mut timing = WatchReplyTiming::default();
                let send = |response, task_id: &str, timing: &WatchReplyTiming| {
                    timing.send(tx, response, budget, worker.then_some(task_id));
                };
                let recovery_started = Instant::now();
                // Configure acknowledges the route before its replay tail finishes.
                // Resolve the durable record before starting the wait, off executor
                // slots, and without replaying unrelated tasks or relaxing the session.
                let stopping = yield_signal
                    .as_ref()
                    .is_some_and(|signal| signal.stop_requested());
                if !stopping
                    && !observation_only
                    && registry.observed_status(&task_id, &session, 0).is_none()
                {
                    registry.set_worker_wait_window(Duration::from_millis(worker_limit_ms));
                    if let Err(error) = registry.recover_watch_task(
                        &storage_dir,
                        &session,
                        &task_id,
                        project_root.as_deref(),
                        harness.as_deref(),
                    ) {
                        timing.recovery = recovery_started.elapsed();
                        let response = Response::error(&thread_id, "task_recovery_failed", error);
                        if !measure(&mut timing.settle, || {
                            yield_signal
                                .as_ref()
                                .is_some_and(|signal| restart::watch_finished(signal, &response))
                        }) {
                            send(response, &task_id, &timing);
                        }
                        return;
                    }
                }
                timing.recovery = recovery_started.elapsed();
                let watch = WatchJob {
                    registry,
                    task_id,
                    session,
                    pattern,
                    limit_ms,
                    worker,
                    hints,
                    worker_limit_ms,
                    primary_cap_ms,
                    budget,
                    observation_only,
                    storage_dir,
                    project_root,
                    yield_signal,
                };
                let completion_hold = if !observation_only && !stopping {
                    watch
                        .registry
                        .hold_completion_for_watch(&watch.task_id, &watch.session)
                } else {
                    None
                };
                let reply = |mut snapshot: BgTaskSnapshot, waited: &mut Waited| {
                    if let Some(slot) = &capture {
                        capture::store(slot, &mut snapshot, waited);
                    }
                    let terminal = snapshot.info.status.is_terminal();
                    let mut response = watch.reply(&thread_id, snapshot, waited);
                    if terminal {
                        response.notices.terminal_watch = completion_hold.clone();
                    } else if let Some(wait) = watch
                        .registry
                        .program_door_wait(&watch.task_id, &watch.session)
                    {
                        super::bash_orchestrate::append_program_door_wait(
                            &mut response,
                            &wait.line,
                        );
                    }
                    response
                };
                if !stopping && measure(&mut timing.status, || watch.observed_status(0)).is_none() {
                    let response = Response::error(
                        &thread_id,
                        "task_not_found",
                        format_unknown_polled_task_message(&watch.task_id, &shell_tool),
                    );
                    if !measure(&mut timing.settle, || {
                        watch
                            .yield_signal
                            .as_ref()
                            .is_some_and(|signal| restart::watch_finished(signal, &response))
                    }) {
                        send(response, &watch.task_id, &timing);
                    }
                    return;
                }
                if let (Some(signal), Some(wait)) = (&watch.yield_signal, restart_wait) {
                    restart::watch_waiting(signal, wait);
                }
                let (mut waited, snapshot) = loop {
                    let Some(mut waited) = watch.wait_with_timing(
                        &worker_cancellation,
                        &mut timing,
                        capture.is_some(),
                        &last_look,
                    ) else {
                        // Cancelled: the transport already answered the call.
                        return;
                    };
                    // The task was already resolved under this route's identity. Do not
                    // re-adopt another session's task through status's relaxed fallback if
                    // the record disappears while the watch is waiting.
                    let snapshot =
                        measure(&mut timing.preview, || watch.observed_status(PREVIEW_BYTES));
                    // A person's message released this held watch: its current state
                    // becomes the call's result. If that release does not commit, the
                    // watch keeps waiting as if it had never been asked.
                    let release = watch
                        .yield_signal
                        .as_ref()
                        .filter(|signal| restart::release_observed(signal));
                    match (release, snapshot) {
                        (Some(signal), Some(snapshot))
                            if snapshot.info.status != BgTaskStatus::FateUnknown =>
                        {
                            let response =
                                measure(&mut timing.format, || reply(snapshot, &mut waited));
                            if measure(&mut timing.settle, || {
                                restart::offer_release(signal, &response)
                            }) {
                                send(response, &watch.task_id, &timing);
                                return;
                            }
                            if let Some(slot) = &capture {
                                // The release did not commit, so its facts do not
                                // belong to the result of the continuing wait.
                                slot.take();
                            }
                        }
                        (_, snapshot) => break (waited, snapshot),
                    }
                };
                let response = match snapshot {
                    Some(snapshot)
                        if snapshot.info.status == BgTaskStatus::FateUnknown
                            && watch
                                .yield_signal
                                .as_ref()
                                .is_some_and(|signal| restart::watch_is_held(signal)) =>
                    {
                        restart::watch_unknown(watch.yield_signal.as_ref().unwrap());
                        return;
                    }
                    Some(snapshot) => measure(&mut timing.format, || reply(snapshot, &mut waited)),
                    None => Response::error(
                        &thread_id,
                        "task_not_found",
                        format_unknown_polled_task_message(&watch.task_id, &shell_tool),
                    ),
                };
                if let Some(sink) = timing_sink {
                    let _ = sink.set(timing);
                }
                if let Some(signal) = &watch.yield_signal {
                    measure(&mut timing.settle, || {
                        restart::watch_finished(signal, &response)
                    });
                }
                send(response, &watch.task_id, &timing);
            })
        },
    ) {
        return DispatchOutcome::Immediate(Response::error(
            &id,
            "internal_error",
            format!("failed to start bash watch worker: {error}"),
        ));
    }

    let mut settled = false;
    let disconnect_id = id.clone();
    DispatchOutcome::Deferred(PendingResponse::from_receiver(
        id,
        req.session().to_string(),
        "bash_watch".to_string(),
        rx,
        move |_, completion| {
            let _availability = reply_availability.as_ref().map(|tools| tools.enter());
            if settled {
                return None;
            }
            match completion {
                Ok(response) => {
                    settled = true;
                    Some(response)
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    settled = true;
                    Some(Response::error(
                        &disconnect_id,
                        "watch_interrupted",
                        format!("bash_watch: the watch ended without a result; the task keeps running.{}", watch_again_hint()),
                    ))
                }
                Err(mpsc::TryRecvError::Empty) => None,
            }
        },
    )
    .with_cancellation(cancellation)
    .with_shutdown(Box::new(move |_| {
        let _availability = shutdown_availability.as_ref().map(|tools| tools.enter());
        interrupted.reply(&interrupted_id)
    })))
}

fn watch_again_hint() -> &'static str {
    crate::tool_gate::reply_hint("bash_watch", " Call bash_watch again to keep waiting.")
}

/// What a watch last saw of its command, and when AFT will kill that command.
/// `None` while the watch hasn't seen it running, and once it has ended.
#[derive(Clone, Default)]
struct LastLook(Arc<Mutex<Option<(BgTaskSnapshot, String)>>>);

impl LastLook {
    fn slot(&self) -> std::sync::MutexGuard<'_, Option<(BgTaskSnapshot, String)>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// Answers a watch that AFT must end because it restarts. The command itself
/// goes on, so the reply is the one of a wait that reached its limit.
///
/// The loop that serves all calls makes this reply. Asking the task for its
/// state could keep that loop waiting while the task saves something to a slow
/// disk, so the reply uses only what the watch saw last.
struct RestartedWatch {
    capture: Option<crate::capture::Slot>,
    last_look: LastLook,
    job: WatchJob,
}

impl RestartedWatch {
    fn reply(&self, id: &str) -> Response {
        let Some((mut snapshot, deadline)) = self.last_look.slot().take() else {
            // Nothing is known about the command yet, or it has ended and its
            // output must still be read. The restarted AFT can answer the same
            // call in full.
            return Response::error_with_data(
                id,
                "module_reloading",
                "bash_watch was not completed because AFT is restarting; retry the call",
                json!({ "retryable": true }),
            );
        };
        let mut waited = self.job.waited_so_far(WaitReason::Timeout);
        if let Some(slot) = &self.capture {
            capture::store(slot, &mut snapshot, &mut waited);
        }
        // A look at a running command doesn't read its output, so the reply
        // doesn't say anything about it.
        let text = self.job.render_with(&snapshot, &waited, None, &deadline);
        answer(id, &snapshot, &waited, text)
    }
}

struct WatchJob {
    registry: BgTaskRegistry,
    task_id: String,
    session: String,
    pattern: Option<WaitPattern>,
    limit_ms: u64,
    worker: bool,
    hints: crate::bash_background::BashHintNames,
    worker_limit_ms: u64,
    primary_cap_ms: u64,
    budget: ReplyBudget,
    observation_only: bool,
    storage_dir: std::path::PathBuf,
    project_root: Option<std::path::PathBuf>,
    /// Set when the watch may be handed back early (see [`YieldSignal`]).
    yield_signal: Option<Arc<YieldSignal>>,
}

impl WatchJob {
    fn observed_status(&self, preview_bytes: usize) -> Option<BgTaskSnapshot> {
        if self.observation_only {
            self.registry
                .observation_status(
                    &self.task_id,
                    &self.session,
                    self.project_root.as_deref(),
                    &self.storage_dir,
                    preview_bytes,
                )
                .map(|(snapshot, _)| snapshot)
        } else {
            self.registry
                .observed_status(&self.task_id, &self.session, preview_bytes)
        }
    }

    /// A wait that ends now for `reason`, without a match.
    fn waited_so_far(&self, reason: WaitReason) -> Waited {
        let started = self.budget.received_at;
        let deadline = self
            .budget
            .cap(started + Duration::from_millis(self.limit_ms));
        Waited {
            reason,
            elapsed_ms: self.budget.elapsed().as_millis() as u64,
            limit_ms: deadline.saturating_duration_since(started).as_millis() as u64,
            matched: None,
            masked_match: None,
            scan_incomplete: false,
            read_failed: false,
            output_skipped: false,
        }
    }

    #[cfg(test)]
    fn wait(&self, cancellation: &crate::executor::JobCancellation) -> Option<Waited> {
        let timing = &mut WatchReplyTiming::default();
        self.wait_with_timing(cancellation, timing, false, &LastLook::default())
    }

    /// Waits until the task exits, the pattern matches, or the limit passes.
    /// `None` when the call was cancelled first.
    fn wait_with_timing(
        &self,
        cancellation: &crate::executor::JobCancellation,
        timing: &mut WatchReplyTiming,
        capture_match: bool,
        last_look: &LastLook,
    ) -> Option<Waited> {
        // A request may arrive before the waiter is registered. The request
        // flag is also checked before parking, without taking the waiter lock.
        let _waiter = self
            .yield_signal
            .as_ref()
            .map(|signal| signal.register_waiter(cancellation));
        let started = self.budget.received_at;
        let deadline = self
            .budget
            .cap(started + Duration::from_millis(self.limit_ms));
        let mut stdout = StreamScan::default();
        let mut stderr = StreamScan::default();
        // The captures as they were just before the scan that last read them
        // to their end.
        let mut scanned: Option<WaitCaptureStamp> = None;
        let waited = |reason, matched| Waited {
            matched,
            ..self.waited_so_far(reason)
        };
        loop {
            if self
                .yield_signal
                .as_ref()
                .is_some_and(|signal| signal.stop_requested())
            {
                return Some(waited(WaitReason::Timeout, None));
            }
            let held = self
                .yield_signal
                .as_ref()
                .is_some_and(|signal| restart::watch_is_held(signal));
            if cancellation.cancel_already_requested() && !held {
                return None;
            }
            // A worker waiting on its task keeps the task's default hard kill
            // at least one worker wait limit away, as every other worker wait
            // does (see `BgTaskRegistry::renew_hard_kill`).
            let status_started = Instant::now();
            if self.worker && !self.observation_only {
                self.registry.renew_hard_kill(
                    &self.task_id,
                    &self.session,
                    Duration::from_millis(self.worker_limit_ms),
                );
            }
            let snapshot = self.observed_status(0);
            // Asks the task for its deadline before the slot is locked, so
            // that a restart never waits for the task through this slot.
            let look = snapshot
                .as_ref()
                .filter(|snapshot| !snapshot.info.status.is_terminal())
                .map(|snapshot| (snapshot.clone(), self.kill_deadline_text(snapshot)));
            *last_look.slot() = look;
            timing.last_status = status_started.elapsed();
            timing.status += timing.last_status;
            let mut terminal = snapshot
                .as_ref()
                .is_none_or(|snapshot| snapshot.info.status.is_terminal());
            if !terminal {
                // tool-provider CONTRACT.md §4.4: the completed running-state
                // observation proves supervision is live, even without output.
                cancellation.report_progress();
            }
            if let (Some(pattern), Some(snapshot)) = (&self.pattern, &snapshot) {
                // Opening and validating the captures is most of a look's
                // cost, so a look at a running task skips it while nothing was
                // written. The look that sees the task's end always scans.
                let stamp = if terminal {
                    None
                } else {
                    measure(&mut timing.scan, || {
                        self.capture_stamp(snapshot, &mut stdout, &stderr)
                    })
                };
                let unchanged = stamp.is_some() && stamp == scanned;
                if !unchanged && !stdout.read_timed_out {
                    let mut masked_match = None;
                    if let Some(found) = measure(&mut timing.scan, || {
                        self.scan_with_capture(
                            pattern,
                            snapshot,
                            &mut stdout,
                            &mut stderr,
                            capture_match.then_some(&mut masked_match),
                        )
                    }) {
                        let mut result = waited(WaitReason::Matched, Some(found));
                        result.masked_match = masked_match;
                        return Some(result);
                    }
                    // A read that failed has not seen what the stamp shows.
                    scanned = stamp.filter(|stamp| {
                        !stdout.read_failed
                            && !stderr.read_failed
                            && stamp.read_to_end(stdout.next, stderr.next)
                    });
                }
                // Task exit is not the end of a paged scan. Check unread
                // captured bytes before reporting a terminal non-match.
                terminal &= !stdout.has_more && !stderr.has_more;
            }
            // The filesystem access cap can expire before the reply deadline.
            // Do not spin retrying failed I/O or turn unread output into EOF.
            if stdout.read_timed_out || stderr.read_timed_out {
                let mut result = waited(
                    if terminal {
                        WaitReason::Exited
                    } else {
                        WaitReason::Timeout
                    },
                    None,
                );
                result.read_failed = true;
                result.output_skipped = stdout.skipped || stderr.skipped;
                return Some(result);
            }
            let now = self.budget.now();
            // A nearby process kill may extend an ordinary watch limit, never
            // the reply deadline: the caller must receive its task id in time.
            let window_dropped = stdout.dropped || stderr.dropped;
            let read_failed = stdout.read_failed || stderr.read_failed;
            // A handed-back watch ends the way a watch whose limit passed
            // does, reporting how long it actually waited.
            if now >= self.budget.deadline
                || self
                    .yield_signal
                    .as_ref()
                    .is_some_and(|signal| signal.requested())
            {
                if !terminal && now < deadline {
                    if let Some(signal) = &self.yield_signal {
                        restart::observe_watch_release(signal);
                    }
                }
                let mut result = waited(
                    if terminal {
                        WaitReason::Exited
                    } else {
                        WaitReason::Timeout
                    },
                    None,
                );
                result.scan_incomplete = terminal && window_dropped;
                result.read_failed = read_failed;
                result.output_skipped = stdout.skipped || stderr.skipped;
                return Some(result);
            }
            let kill_remaining = if self.worker {
                measure(&mut timing.status, || {
                    self.registry
                        .hard_kill_remaining(&self.task_id, &self.session)
                })
            } else {
                None
            };
            if let Some(reason) =
                wait_limit_outcome(now >= deadline, terminal, self.worker, kill_remaining)
            {
                let mut result = waited(reason, None);
                result.scan_incomplete = reason == WaitReason::Exited && window_dropped;
                result.read_failed = read_failed;
                result.output_skipped = stdout.skipped || stderr.skipped;
                return Some(result);
            }
            if !read_failed && (stdout.has_more || stderr.has_more) {
                continue;
            }
            // The wait timer might not count time spent suspended. Keep the
            // longest interval to one second so the reply deadline is checked
            // within a second of resuming.
            // A pattern keeps the shorter cadence because new output does not
            // wake the watch.
            let delay = if self.pattern.is_some() {
                Duration::from_millis(100)
            } else {
                poll_delay(now.saturating_duration_since(started))
            };
            let pause = if now >= deadline {
                // The command is about to be killed; keep polling until the
                // terminal timeout result is visible instead of handing it off.
                delay
            } else {
                delay.min(deadline - now)
            }
            .min(self.budget.deadline - now);
            let yielded = || {
                let requested = self
                    .yield_signal
                    .as_ref()
                    .is_some_and(|signal| signal.requested());
                #[cfg(all(test, unix))]
                let requested = poll_tests::before_park(pause, requested);
                requested
            };
            let park_started = Instant::now();
            if held {
                cancellation.wait_for_wake(pause, yielded);
            } else if cancellation.wait_for_cancellation_or(pause, yielded)
                && !self
                    .yield_signal
                    .as_ref()
                    .is_some_and(|signal| restart::watch_is_held(signal) || signal.stop_requested())
            {
                return None;
            }
            timing.last_park = park_started.elapsed();
            timing.last_park_overrun = timing.last_park.saturating_sub(pause);
        }
    }

    /// The state of a running task's captures before a scan, or `None` when
    /// the scan is due anyway: pages are left to read, the reply is due, or
    /// the files can't be judged without opening them.
    fn capture_stamp(
        &self,
        snapshot: &BgTaskSnapshot,
        stdout: &mut StreamScan,
        stderr: &StreamScan,
    ) -> Option<WaitCaptureStamp> {
        if stdout.has_more || stderr.has_more || self.budget.now() >= self.budget.deadline {
            return None;
        }
        self.registry
            .wait_capture_stamp_until(
                &self.task_id,
                &self.session,
                &snapshot.info.mode,
                self.budget.io_deadline(self.budget.deadline),
            )
            .unwrap_or_else(|error| {
                // Reading the pages would wait for the same stalled disk
                // again. End the wait as a page read that timed out does.
                stdout.read_timed_out = error.kind() == std::io::ErrorKind::TimedOut;
                None
            })
    }

    #[cfg(test)]
    fn scan(
        &self,
        pattern: &WaitPattern,
        snapshot: &BgTaskSnapshot,
        stdout: &mut StreamScan,
        stderr: &mut StreamScan,
    ) -> Option<(String, u64, Option<&'static str>)> {
        self.scan_with_capture(pattern, snapshot, stdout, stderr, None)
    }

    /// Reads the task's new output and looks for the pattern in it. The
    /// streams are scanned apart, so a stdout tail and a stderr head never
    /// form a match together; stdout is checked first.
    fn scan_with_capture(
        &self,
        pattern: &WaitPattern,
        snapshot: &BgTaskSnapshot,
        stdout: &mut StreamScan,
        stderr: &mut StreamScan,
        masked_match: Option<&mut Option<String>>,
    ) -> Option<(String, u64, Option<&'static str>)> {
        #[cfg(all(test, unix))]
        poll_tests::count_scan();
        let pty = snapshot.info.mode == BgMode::Pty;
        let streams: [(&mut StreamScan, TaskArtifact, Option<&'static str>); 2] = if pty {
            [
                (stdout, TaskArtifact::Pty, None),
                (stderr, TaskArtifact::Stderr, None),
            ]
        } else {
            [
                (stdout, TaskArtifact::Stdout, Some("stdout")),
                (stderr, TaskArtifact::Stderr, Some("stderr")),
            ]
        };
        for (index, (scan, artifact, label)) in streams.into_iter().enumerate() {
            if pty && index == 1 {
                break;
            }
            if self.budget.now() >= self.budget.deadline {
                scan.has_more = true;
                continue;
            }
            let page = if self.observation_only {
                self.registry
                    .observation_status(
                        &self.task_id,
                        &self.session,
                        self.project_root.as_deref(),
                        &self.storage_dir,
                        0,
                    )
                    .ok_or_else(|| {
                        std::io::Error::new(std::io::ErrorKind::NotFound, "task_not_found")
                    })
                    .and_then(|(_, paths)| {
                        self.registry.observation_artifact_page_until(
                            paths,
                            artifact,
                            scan.next,
                            self.budget.io_deadline(self.budget.deadline),
                        )
                    })
            } else {
                self.registry.read_artifact_page_until(
                    &self.task_id,
                    &self.session,
                    artifact,
                    scan.next,
                    self.budget.io_deadline(self.budget.deadline),
                )
            };
            let page = match page {
                Ok(page) => page,
                Err(error) => {
                    // The helper's queue-wait or access cap can expire before the reply deadline.
                    // A timed-out read did not establish EOF, even for an exited task.
                    scan.read_timed_out = error.kind() == std::io::ErrorKind::TimedOut;
                    scan.read_failed = true;
                    scan.has_more =
                        scan.read_timed_out || self.budget.now() >= self.budget.deadline;
                    continue;
                }
            };
            scan.read_failed = false;
            scan.has_more = page.has_more;
            // The terminal cap can cut the front off a capture between two
            // pages, which shifts every offset in it. Move this scan's offsets
            // to the file as it is now, and read again from there. A page
            // that already starts there, such as the first page of a capture
            // cut before the watch began, is scanned as it is.
            if page.removed_prefix != scan.removed_prefix {
                let read_from = scan.next;
                scan.rebase_after_cut(page.removed_prefix);
                if scan.next != read_from {
                    scan.has_more = true;
                    continue;
                }
            }
            let bytes = page.bytes;
            let next = page.next_offset;
            if bytes.is_empty() {
                // A deferred match whose stream turned out to end there is a
                // real match of the whole output; nothing new needs reading.
                if !(scan.deferred && !scan.has_more) {
                    continue;
                }
            } else {
                if scan.buffer.is_empty() {
                    scan.base = scan.next;
                }
                scan.next = next.max(scan.next + bytes.len() as u64);
                scan.buffer.extend_from_slice(&bytes);
            }
            scan.deferred = false;
            if let Some(found) = pattern.regex().find_at(&scan.buffer, scan.search_from) {
                // A page ends where the read stopped, not where the output
                // ends. A regex match that reaches the end of the buffer may
                // depend on what follows ($, \z, \b, a greedy repeat). So can
                // a match just before an incomplete UTF-8 character, which can
                // look like a non-word byte. Literal matches need no lookahead.
                let end_dependent = matches!(pattern, WaitPattern::Regex(_))
                    && scan.has_more
                    && found.end() >= regex_page_boundary(&scan.buffer);
                if !end_dependent {
                    // A capped file may begin mid-credential, and a live
                    // stream may end before the rest of a credential arrives.
                    let starts_capture = scan.base == 0 && page.removed_prefix == 0;
                    let ends_capture = snapshot.info.status.is_terminal() && !scan.has_more;
                    if let Some(masked_match) = masked_match {
                        *masked_match = self.registry.masked_watch_match(
                            &self.task_id,
                            &self.session,
                            &scan.buffer,
                            found.range(),
                            (starts_capture, ends_capture),
                            scan.base,
                        );
                    }
                    let reply_match = if matches!(pattern, WaitPattern::Substring(..)) {
                        // A literal match can only repeat the caller's own pattern.
                        String::from_utf8_lossy(found.as_bytes()).into_owned()
                    } else {
                        self.registry.agent_watch_match(
                            &self.task_id,
                            &self.session,
                            &self.storage_dir,
                            &scan.buffer,
                            found.range(),
                            (starts_capture, ends_capture),
                            scan.base,
                        )
                    };
                    return Some((reply_match, scan.base + found.start() as u64, label));
                }
                scan.deferred = true;
            }
            let cut = pattern.keep_from(scan.buffer.len());
            if cut > 0 {
                let regex = matches!(pattern, WaitPattern::Regex(_));
                let context = if regex {
                    cut.min(REGEX_SCAN_CONTEXT_BYTES)
                } else {
                    0
                };
                scan.buffer.drain(..cut - context);
                scan.base += (cut - context) as u64;
                scan.search_from = context;
                scan.dropped |= regex;
            }
        }
        None
    }

    /// The watch result, rendered the way the plugins render it for the same
    /// role, plus the task's own kill deadline.
    fn reply(&self, id: &str, mut snapshot: BgTaskSnapshot, waited: &Waited) -> Response {
        if !self.observation_only {
            self.registry
                .apply_terminal_watch_preview(&self.session, &mut snapshot);
        }
        let mut text = self.render(&snapshot, waited);
        if let Some(note) = snapshot.program_door_result_note.as_deref() {
            text.push('\n');
            text.push_str(note);
        }
        if matches!(waited.reason, WaitReason::Timeout)
            && !snapshot.info.status.is_terminal()
            && !self.observation_only
        {
            let line = self
                .registry
                .take_folder_wait_line(&self.task_id, &self.session);
            if let Some(line) = line {
                text.push('\n');
                text.push_str(&line);
            }
        }
        answer(id, &snapshot, waited, text)
    }

    fn render(&self, snapshot: &BgTaskSnapshot, waited: &Waited) -> String {
        self.render_with(
            snapshot,
            waited,
            Some(&worker_output(snapshot)),
            &self.kill_deadline_text(snapshot),
        )
    }

    /// The reply's text, made without asking the task for anything. `output`
    /// is what a worker reads about the output of a running command, `None`
    /// when it isn't known. `deadline` says when AFT kills the command.
    fn render_with(
        &self,
        snapshot: &BgTaskSnapshot,
        waited: &Waited,
        output: Option<&str>,
        deadline: &str,
    ) -> String {
        let status = status_name(&snapshot.info.status);
        let running = !snapshot.info.status.is_terminal();
        let exit = snapshot
            .exit_code
            .map(|code| format!(" (exit {code})"))
            .unwrap_or_default();
        let duration = snapshot
            .info
            .duration_ms
            .map(|ms| format!(" {}s", (ms as f64 / 1000.0).round() as u64))
            .unwrap_or_default();
        let mut text = format!("Task {}: {status}{exit}{duration}", self.task_id);
        if let Some(warning) = &snapshot.remote_result_warning {
            text.push('\n');
            text.push_str(warning);
        }
        // Only a primary's watch is bounded by the configured cap.
        let cap_note = if !self.worker && waited.limit_ms >= self.primary_cap_ms {
            ", the session wait limit"
        } else {
            ""
        };
        let waited_text = format!(
            "Waited {}ms (limit {}ms{cap_note})",
            waited.elapsed_ms, waited.limit_ms
        );
        match waited.reason {
            WaitReason::Matched => {
                let (matched, offset, stream) = waited
                    .matched
                    .as_ref()
                    .expect("a matched watch carries its match");
                let stream = stream.map(|s| format!(" in {s}")).unwrap_or_default();
                text.push_str(&format!(
                    "\n{waited_text}; matched {}{stream} at offset {offset}.",
                    Value::String(matched.clone())
                ));
            }
            WaitReason::Timeout if self.pattern.is_none() && !running => {
                text.push_str(&format!("\n{waited_text}; task already exited."));
            }
            WaitReason::Timeout if self.pattern.is_none() => {
                let elapsed = waited.elapsed_ms;
                let limit = waited.limit_ms;
                if snapshot.phase == Some("submitting") {
                    text.push_str(&format!("\nStill submitting after {elapsed}ms of waiting (limit {limit}ms{cap_note}); the runner has not confirmed input capture."));
                } else {
                    let state = if snapshot.remote_not_started {
                        "Not started yet"
                    } else {
                        "Still running"
                    };
                    text.push_str(&format!(
                        "\n{state} after {elapsed}ms of waiting (limit {limit}ms{cap_note})."
                    ));
                }
                if self.worker {
                    if let Some(ms) = time_run(snapshot) {
                        text.push_str(&format!(" It has run for {}.", format_wait_limit(ms)));
                    }
                    text.push_str(if crate::tool_gate::reply_tool_available("bash_watch") {
                        " Call bash_watch again to keep waiting; don't report a result until the command finishes."
                    } else {
                        " Don't report a result until the command finishes."
                    });
                    if let Some(output) = output {
                        text.push('\n');
                        text.push_str(output);
                    }
                } else {
                    text.push_str(
                        " Do other work or end your turn; the completion reminder wakes you.",
                    );
                }
            }
            WaitReason::Timeout if snapshot.phase == Some("submitting") => {
                text.push_str(&format!(
                    "\n{waited_text}; timeout reached without match. The task is still submitting; the runner has not confirmed input capture.{}", watch_again_hint()
                ));
            }
            // A terminal task can still time out here when the watch ran out of
            // time while scanning output pages captured before the task exited.
            WaitReason::Timeout if !running => {
                text.push_str(&format!("\n{waited_text}; watch limit reached while scanning captured output. {TERMINAL_SCAN_INCOMPLETE}"));
                if waited.output_skipped {
                    text.push(' ');
                    text.push_str(OUTPUT_DROPPED_SCAN_INCOMPLETE);
                }
            }
            WaitReason::Timeout if self.worker => {
                text.push_str(&format!(
                    "\n{waited_text}; timeout reached without match. {}",
                    self.worker_still_running(snapshot, waited.elapsed_ms, output)
                ));
            }
            WaitReason::Timeout => {
                let state = if snapshot.remote_not_started {
                    "hasn't started yet"
                } else {
                    "is still running"
                };
                text.push_str(&format!(
                    "\n{waited_text}; timeout reached without match. The command {state}; this is not a failure. Watch again, do other work, or end your turn: the completion reminder wakes you."
                ));
            }
            WaitReason::Exited => {
                let exit = snapshot
                    .exit_code
                    .map(|code| format!(", exit {code}"))
                    .unwrap_or_default();
                if waited.read_failed {
                    text.push_str(&format!("\n{waited_text}. {TERMINAL_SCAN_INCOMPLETE}"));
                } else {
                    text.push_str(&format!("\n{waited_text}; task exited ({status}{exit})."));
                }
                if waited.output_skipped {
                    text.push(' ');
                    text.push_str(OUTPUT_DROPPED_SCAN_INCOMPLETE);
                }
                if waited.scan_incomplete {
                    text.push(' ');
                    text.push_str(REGEX_WINDOW_SCAN_INCOMPLETE);
                }
            }
        }
        if !running && !snapshot.output_preview.is_empty() {
            text.push('\n');
            text.push_str(&snapshot.output_preview);
        }
        let protection = aft_base::settings_notes::PROTECTION_NOTICE;
        if snapshot.settings_protection_notice
            && !snapshot
                .output_preview
                .lines()
                .any(|line| line == protection)
        {
            text.push('\n');
            text.push_str(protection);
        }
        if !deadline.is_empty() {
            text.push('\n');
            text.push_str(deadline);
        }
        text
    }

    /// Mirrors `workerWatchStillRunning` in the plugins: the deadline that
    /// passed belongs to the watch, not the command, so the worker is told the
    /// command is still running, how long it has run, what it printed last,
    /// and how to wait again or stop it.
    fn worker_still_running(
        &self,
        snapshot: &BgTaskSnapshot,
        waited_ms: u64,
        output: Option<&str>,
    ) -> String {
        let task_id = &self.task_id;
        let ran = time_run(snapshot)
            .map(|ms| format!(" It has run for {}.", format_wait_limit(ms)))
            .unwrap_or_default();
        let state = if snapshot.remote_not_started {
            "hasn't started yet,"
        } else {
            "is still running"
        };
        let output = output.map(|text| format!("\n{text}")).unwrap_or_default();
        let next = worker_watch_next_steps(task_id, self.hints);
        format!(
            "The command {state} after {} of watching; this is not a failure.{ran}{next} Don't report a result until it finishes.{output}",
            format_wait_limit(waited_ms)
        )
    }

    /// Mirrors `taskKillDeadlineText` in the plugins: how the task was killed
    /// when a hard limit fired, or its own kill deadline while it runs.
    fn kill_deadline_text(&self, snapshot: &BgTaskSnapshot) -> String {
        if snapshot.info.status == BgTaskStatus::TimedOut {
            return match snapshot.info.status_reason.as_deref() {
                Some(reason) if !reason.is_empty() => format!("The task was {reason}."),
                _ => "The task was killed by its time limit (exit 124).".to_string(),
            };
        }
        if snapshot.info.status.is_terminal() {
            return String::new();
        }
        // A remote task has no AFT kill clock: say where it is on the build
        // server instead (capturing inputs, queued, or when the runner stops it).
        if let Some(note) = &snapshot.remote_phase_note {
            return remote_phase_sentence(note);
        }
        kill_deadline_sentence(
            self.registry
                .hard_kill_deadline(&self.task_id, &self.session),
            snapshot.info.started_at,
            self.worker,
        )
    }
}

/// Follow-up calls offered when the watch, but not the command, has timed out.
pub fn worker_watch_next_steps(
    task_id: &str,
    hints: crate::bash_background::BashHintNames,
) -> String {
    use crate::tool_gate::reply_tool_available;
    let task_arg = hints.task_id;
    let timeout_arg = hints.timeout_ms;
    let mut next = String::new();
    if reply_tool_available("bash_watch") {
        next.push_str(&format!(" Call bash_watch({{ {task_arg}: \"{task_id}\" }}) again to keep waiting (without {timeout_arg} a watch waits up to the worker wait limit, then reports it is still running)"));
    }
    if reply_tool_available("bash_kill") {
        let join = if next.is_empty() { " Use " } else { ", or " };
        next.push_str(&format!(
            "{join}bash_kill({{ {task_arg}: \"{task_id}\" }}) if it should have finished by now"
        ));
    }
    if !next.is_empty() {
        next.push('.');
    }
    next
}

/// Turns `note` (from `remote_phase_note`) into a sentence: first character
/// upper-cased, a period added if missing. An empty note gives an empty string.
fn remote_phase_sentence(note: &str) -> String {
    let mut chars = note.chars();
    match chars.next() {
        Some(first) => format!(
            "{}{}{}",
            first.to_uppercase(),
            chars.as_str(),
            if note.ends_with('.') { "" } else { "." }
        ),
        None => String::new(),
    }
}

/// The first byte whose interpretation can change when more bytes arrive.
fn regex_page_boundary(bytes: &[u8]) -> usize {
    let end = bytes.len();
    for start in (end.saturating_sub(3)..end).rev() {
        let width = bytes[start].leading_ones() as usize;
        if (2..=4).contains(&width)
            && start + width > end
            && std::str::from_utf8(&bytes[start..]).is_err_and(|error| error.error_len().is_none())
        {
            return start;
        }
    }
    end
}

/// The call's result, with `text` for the caller to read.
fn answer(id: &str, snapshot: &BgTaskSnapshot, waited: &Waited, text: String) -> Response {
    let mut data = json!(snapshot);
    data["waited"] = json!({
        "reason": match waited.reason {
            WaitReason::Matched => "matched",
            WaitReason::Exited => "exited",
            WaitReason::Timeout => "timeout",
        },
        "elapsed_ms": waited.elapsed_ms,
        "limit_ms": waited.limit_ms,
    });
    if waited.scan_incomplete || waited.output_skipped || waited.read_failed {
        data["waited"]["scan_incomplete"] = json!(true);
    }
    if waited.output_skipped {
        data["waited"]["scan_incomplete_reason"] = json!("output_dropped");
    }
    if let Some((text, offset, stream)) = &waited.matched {
        data["waited"]["match"] = json!(text);
        data["waited"]["match_offset"] = json!(offset);
        if let Some(stream) = stream {
            data["waited"]["match_stream"] = json!(stream);
        }
    }
    data["output"] = json!(text);
    Response::success(id, data)
}

/// How long the command has run, or `None` while a remote job still waits.
fn time_run(snapshot: &BgTaskSnapshot) -> Option<u64> {
    snapshot
        .info
        .duration_ms
        .filter(|_| !snapshot.remote_not_started)
}

fn status_name(status: &BgTaskStatus) -> String {
    serde_json::to_value(status)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_else(|| "unknown".to_string())
}

fn worker_output(snapshot: &BgTaskSnapshot) -> String {
    let tail = output_tail(&snapshot.output_preview);
    if tail.is_empty() {
        "No output yet.".to_string()
    } else {
        format!("Recent output:\n{tail}")
    }
}

/// The last lines of `output`, so a worker can judge whether a command is stuck.
fn output_tail(output: &str) -> String {
    let trimmed = output.trim_end();
    // A single log line can be megabytes long. Limit bytes before counting
    // lines, and keep the suffix on a UTF-8 boundary.
    let mut from = trimmed.len().saturating_sub(WORKER_OUTPUT_TAIL_BYTES);
    while !trimmed.is_char_boundary(from) {
        from += 1;
    }
    let trimmed = &trimmed[from..];
    let lines: Vec<&str> = trimmed.split('\n').collect();
    let start = lines.len().saturating_sub(WORKER_OUTPUT_TAIL_LINES);
    lines[start..].join("\n")
}

#[cfg(all(test, unix))]
#[path = "bash_watch_keepalive_tests.rs"]
mod keepalive_tests;

#[cfg(all(test, unix))]
#[path = "bash_watch_poll_tests.rs"]
mod poll_tests;

#[cfg(all(test, unix))]
#[path = "bash_watch_scan_tests.rs"]
mod scan_tests;

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    use aft_engine::test_bridge::bash_remote::ReplyBudgetTestExt as _;

    #[test]
    fn stop_session_requests_yield_and_cancels_the_watch_executor_token() {
        for already_waiting in [false, true] {
            let signal = super::YieldSignal::default();
            let token = crate::executor::JobCancellation::new();
            let waiter = already_waiting.then(|| signal.register_waiter(&token));
            assert!(signal.stop_for_session());
            let _waiter = waiter.unwrap_or_else(|| signal.register_waiter(&token));
            assert!(signal.requested());
            assert!(token.cancel_already_requested());
            assert!(!signal.is_finished());
            signal.mark_finished();
            assert!(signal.is_finished());
            assert!(!signal.stop_for_session());
        }
    }

    #[test]
    fn remote_progress_sentences_keep_the_approved_final_period() {
        assert_eq!(
            super::remote_phase_sentence("queued on the runner (12 s)"),
            "Queued on the runner (12 s)."
        );
        for note in [
            "The remote job is uploading its files (14s so far).",
            "The remote job is waiting for a free build host (2m 10s so far): room available.",
            "The remote job is connecting to its build host (3s so far).",
        ] {
            assert_eq!(super::remote_phase_sentence(note), note);
        }
    }
    use super::*;
    #[test]
    fn each_line_sync_watch_refuses_delivery() {
        let project = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), project.path());
        let req = serde_json::from_value(json!({"id":"sync-delivery", "command":"bash_watch", "task_id":"task", "deliver":"each_line"})).unwrap();
        let DispatchOutcome::Immediate(response) = handle_deferred(&req, ctx) else {
            panic!("sync delivery must refuse immediately")
        };
        assert!(!response.success);
        assert_eq!(
            serde_json::to_value(&response).unwrap()["message"],
            r#"bash_watch: deliver: "each_line" needs background: true."#
        );
    }

    #[test]
    fn sync_watch_accepts_and_ignores_once() {
        let project = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), project.path());
        for once in [
            None,
            Some(json!(true)),
            Some(json!(false)),
            Some(json!("invalid")),
        ] {
            let mut request = json!({"id":"sync-once", "command":"bash_watch", "task_id":"task", "deliver":"each_line"});
            if let Some(once) = once {
                request["once"] = once;
            }
            let req = serde_json::from_value(request).unwrap();
            let DispatchOutcome::Immediate(response) = handle_deferred(&req, ctx.clone()) else {
                panic!("sync delivery must refuse immediately");
            };
            assert!(!response.success);
            assert_eq!(
                serde_json::to_value(&response).unwrap()["message"],
                r#"bash_watch: deliver: "each_line" needs background: true."#
            );
        }
    }

    #[test]
    fn bash_hint_names_in_watch_errors_follow_the_route_not_the_shared_root() {
        use crate::bash_background::{task_identity_scope, TaskIdentity};

        let project = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), project.path());
        ctx.set_harness(Harness::Pi);
        for (harness, task_arg, timeout_arg) in [
            ("pi", "taskId", "timeoutMs"),
            ("opencode", "taskId", "timeoutMs"),
            ("runner", "taskId", "timeoutMs"),
        ] {
            let _route = task_identity_scope(Some(TaskIdentity {
                harness: harness.into(),
                session: SESSION.into(),
                principal: None,
            }));
            for (params, expected) in [
                (json!({}), format!("bash_watch: missing {task_arg}")),
                (
                    json!({"task_id": TASK, "timeout_ms": 0}),
                    format!("{timeout_arg} must be an integer from 1 to 1800000"),
                ),
            ] {
                let req = serde_json::from_value(json!({
                    "id": "watch-error", "command": "bash_watch", "worker_session": true, "params": params
                })).unwrap();
                let DispatchOutcome::Immediate(response) = handle_deferred(&req, ctx.clone())
                else {
                    panic!("invalid arguments must be refused immediately");
                };
                assert!(!response.success);
                assert_eq!(serde_json::to_value(response).unwrap()["message"], expected);
            }
        }
    }
    use crate::bash_background::persistence::{create_task_layout, write_task_at, PersistedTask};
    use crate::config::Config;
    use crate::harness::Harness;
    use crate::sandbox_spawn::{
        with_authenticated_principal, AuthenticatedPrincipal, PrincipalTrust,
    };

    const SESSION: &str = "alfonso:watch-restart-worker";
    const TASK: &str = "bash-0123456789abcdef";

    fn context(project: &std::path::Path, storage: &std::path::Path) -> Arc<AppContext> {
        Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config {
                project_root: Some(project.into()),
                storage_dir: Some(storage.into()),
                // Another route configured this shared root most recently.
                harness: Some(Harness::Opencode),
                experimental_bash_background: true,
                sandbox: crate::config::SandboxConfig {
                    ..Default::default()
                },
                ..Config::default()
            },
        ))
    }

    fn principal(project: &std::path::Path) -> AuthenticatedPrincipal {
        AuthenticatedPrincipal::RouteBind {
            trust: PrincipalTrust::FirstParty,
            route_channel: 41,
            route_epoch: 1,
            project_root: project.into(),
            harness: "runner".into(),
            session_id: SESSION.into(),
            principal_id: Some("reserved:broca".into()),
        }
    }

    fn request(task: &str, session: &str) -> RawRequest {
        serde_json::from_value(json!({
            "id": "watch-restart",
            "command": "bash_watch",
            "session_id": session,
            "worker_session": true,
            "task_id": task,
            "timeout_ms": MAX_WATCH_TIMEOUT_MS,
        }))
        .unwrap()
    }

    #[test]
    fn approved_watch_worker_admission_failure_is_immediate_internal_error() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), storage.path());
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            aft_engine::test_bridge::bash_remote::bash_background::worker_thread::with_refusal(
                crate::bash_background::worker_thread::Worker::Watch,
                || handle_deferred(&request(TASK, SESSION), ctx),
            )
        }));
        assert!(
            result.is_ok(),
            "worker admission panicked instead of answering the call"
        );
        let DispatchOutcome::Immediate(response) = result.unwrap() else {
            panic!("a refused worker must not leave a pending response");
        };
        assert!(!response.success);
        let wire = serde_json::to_value(response).unwrap();
        assert_eq!(wire["code"], "internal_error");
        assert!(wire["message"]
            .as_str()
            .unwrap()
            .contains("injected worker admission failure"));
    }

    fn approved_terminal_watch_fixture() -> (tempfile::TempDir, WatchJob, BgTaskSnapshot) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), dir.path());
        let bound = principal(dir.path());
        with_authenticated_principal(bound, || {
            persist_failed_task(&ctx);
            let storage = crate::bash_background::task_storage_dir(&ctx);
            let session = crate::bash_background::persistence::session_tasks_dir(&storage, SESSION);
            let layout =
                crate::bash_background::persistence::resolve_task_layout(&session, TASK).unwrap();
            let mut output = vec![b'x'; 3 * 64 * 1024];
            output[65534..65545].copy_from_slice(b"FINAL-MATCH");
            std::fs::write(&layout.paths.stdout, output).unwrap();
            std::fs::write(&layout.paths.stderr, "").unwrap();
            ctx.bash_background()
                .recover_watch_task(&storage, SESSION, TASK, Some(dir.path()), Some("runner"))
                .unwrap();
            let snapshot = ctx
                .bash_background()
                .observed_status(TASK, SESSION, 0)
                .unwrap();
            let job = WatchJob {
                registry: ctx.bash_background().clone(),
                task_id: TASK.into(),
                session: SESSION.into(),
                pattern: Some(WaitPattern::Substring(
                    regex::bytes::Regex::new("FINAL-MATCH").unwrap(),
                    11,
                )),
                limit_ms: 30_000,
                worker: false,
                hints: crate::bash_background::BashHintNames::CATALOG,
                worker_limit_ms: 1_800_000,
                primary_cap_ms: 120_000,
                budget: Instant::now().into(),
                observation_only: false,
                storage_dir: storage,
                project_root: Some(dir.path().into()),
                yield_signal: None,
            };
            (dir, job, snapshot)
        })
    }

    #[test]
    fn approved_watch_scan_buffer_is_bounded_across_pages() {
        let (_dir, job, snapshot) = approved_terminal_watch_fixture();
        let mut stdout = StreamScan::default();
        let mut stderr = StreamScan::default();
        let mut matched = None;
        for _ in 0..8 {
            matched = job.scan(
                job.pattern.as_ref().unwrap(),
                &snapshot,
                &mut stdout,
                &mut stderr,
            );
            assert!(
                stdout.buffer.len() <= 64 * 1024 + 11,
                "scan allocated an unbounded output suffix: {}",
                stdout.buffer.len()
            );
            if matched.is_some() {
                break;
            }
        }
        assert_eq!(matched, Some(("FINAL-MATCH".into(), 65534, Some("stdout"))));
    }

    #[test]
    fn approved_terminal_watch_drains_pages_before_reporting_exit() {
        let (_dir, job, _snapshot) = approved_terminal_watch_fixture();
        let result = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        assert!(matches!(result.reason, WaitReason::Matched));
        assert_eq!(
            result.matched,
            Some(("FINAL-MATCH".into(), 65534, Some("stdout")))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn completion_only_watch_preserves_remote_phase_without_match_language() {
        let (_dir, mut job, mut snapshot) = approved_terminal_watch_fixture();
        job.pattern = None;
        snapshot.info.status = BgTaskStatus::Running;
        snapshot.exit_code = None;
        snapshot.remote_phase_note =
            Some("The remote job is waiting for a free build host (2m 3s so far).".into());
        let waited = Waited {
            reason: WaitReason::Timeout,
            elapsed_ms: 120_009,
            limit_ms: 120_000,
            matched: None,
            masked_match: None,
            scan_incomplete: false,
            read_failed: false,
            output_skipped: false,
        };
        let text = job.render(&snapshot, &waited);
        assert!(
            text.contains("Still running after 120009ms of waiting"),
            "{text}"
        );
        assert!(text.contains("the session wait limit"), "{text}");
        assert!(!text.contains("without match"), "{text}");
        assert!(
            text.ends_with(snapshot.remote_phase_note.as_deref().unwrap()),
            "{text}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn watch_of_a_remote_job_that_has_not_started_does_not_say_it_runs() {
        let (_dir, mut job, mut snapshot) = approved_terminal_watch_fixture();
        snapshot.info.status = BgTaskStatus::Running;
        snapshot.info.duration_ms = Some(600_000);
        snapshot.exit_code = None;
        snapshot.output_preview.clear();
        snapshot.remote_phase_note = Some("queued on the runner (600 s)".into());
        let waited = Waited {
            reason: WaitReason::Timeout,
            elapsed_ms: 8_451,
            limit_ms: 8_400,
            matched: None,
            masked_match: None,
            scan_incomplete: false,
            read_failed: false,
            output_skipped: false,
        };
        let pattern = || {
            let never = regex::bytes::Regex::new("NEVER").unwrap();
            Some(WaitPattern::Substring(never, 5))
        };
        for (worker, pattern, not_started, started) in [
            (false, None, "Not started yet after 8451ms of waiting (limit 8400ms).", "Still running after 8451ms of waiting (limit 8400ms)."),
            (true, None, "Not started yet after 8451ms of waiting (limit 8400ms). Call bash_watch again", "Still running after 8451ms of waiting (limit 8400ms). It has run for 10 minutes. Call bash_watch again"),
            (true, pattern(), "The command hasn't started yet, after 8.5s of watching; this is not a failure. Call bash_watch(", "The command is still running after 8.5s of watching; this is not a failure. It has run for 10 minutes. Call bash_watch("),
            (false, pattern(), "timeout reached without match. The command hasn't started yet; this is not a failure. Watch again", "timeout reached without match. The command is still running; this is not a failure. Watch again"),
        ] {
            job.worker = worker;
            job.pattern = pattern;
            snapshot.remote_not_started = true;
            let waiting = job.render(&snapshot, &waited);
            assert!(waiting.contains(not_started), "{waiting}");
            assert!(waiting.ends_with("Queued on the runner (600 s)."), "{waiting}");
            snapshot.remote_not_started = false;
            let running = job.render(&snapshot, &waited);
            assert!(running.contains(started), "{running}");
            assert_eq!(waiting, running.replace(started, not_started));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn remote_timeout_metadata_cannot_extend_the_worker_watch_limit() {
        use crate::commands::blocking_wait::ReplyBudget;
        use aft_engine::test_bridge::bash_remote::remote_support::accepted_task_past_runner_timeout_for_test;

        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), dir.path());
        let registry = ctx.bash_background().clone();
        let (_task_dir, task) = accepted_task_past_runner_timeout_for_test(&registry, SESSION);
        let now = tokio::time::Instant::now().into_std();
        let job = WatchJob {
            registry,
            task_id: task.task_id().to_owned(),
            session: SESSION.into(),
            pattern: None,
            limit_ms: 1000,
            worker: true,
            hints: crate::bash_background::BashHintNames::CATALOG,
            worker_limit_ms: 60_000,
            primary_cap_ms: 120_000,
            budget: ReplyBudget::with_deadline(
                now - Duration::from_secs(1),
                now + Duration::from_secs(60),
            )
            .with_runtime_clock(),
            observation_only: false,
            storage_dir: crate::bash_background::task_storage_dir(&ctx),
            project_root: Some(dir.path().into()),
            yield_signal: None,
        };
        // Don't enter the watch loop if the remote timeout still looks like
        // an imminent local kill: it would keep polling at the paused instant.
        assert_eq!(
            job.registry.hard_kill_remaining(&job.task_id, SESSION),
            None
        );
        let waited = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        let response = job.reply("remote-watch", job.observed_status(0).unwrap(), &waited);
        assert_eq!(response.data["waited"]["reason"], "timeout");
        assert_eq!(response.data["waited"]["elapsed_ms"], 1000);
        assert_eq!(response.data["status"], "running");
    }

    #[test]
    fn direct_watch_reply_budget_is_due_at_resume_before_scanning_a_match() {
        use std::sync::atomic::{AtomicU64, Ordering};
        let (_dir, mut job, _snapshot) = approved_terminal_watch_fixture();
        let suspend = Box::leak(Box::new(AtomicU64::new(0)));
        job.budget = job.budget.with_suspend_clock(suspend);
        job.limit_ms = 270_000;
        suspend.store(2_000_000, Ordering::SeqCst);
        let result = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        assert!(
            result.matched.is_none(),
            "expired reply budget must not scan more output"
        );
        assert!(result.elapsed_ms >= 2_000_000);
        assert_eq!(result.limit_ms, 270_000);
    }

    #[test]
    fn approved_paged_watch_obeys_cancellation_and_its_original_deadline() {
        let (_dir, mut job, _snapshot) = approved_terminal_watch_fixture();
        job.pattern = Some(WaitPattern::Substring(
            regex::bytes::Regex::new("NEVER").unwrap(),
            5,
        ));
        let cancelled = crate::executor::JobCancellation::new();
        cancelled.request_cancel();
        assert!(job.wait(&cancelled).is_none());
        job.limit_ms = 0;
        let result = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        assert!(matches!(result.reason, WaitReason::Timeout));
        assert!(result.matched.is_none());
    }

    #[test]
    fn approved_terminal_paging_timeout_does_not_claim_task_is_running() {
        let (_dir, mut job, snapshot) = approved_terminal_watch_fixture();
        job.pattern = Some(WaitPattern::Substring(
            regex::bytes::Regex::new("NEVER").unwrap(),
            5,
        ));
        job.limit_ms = 0;
        let result = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        let text = job.render(&snapshot, &result);
        assert!(
            !text.contains("still running"),
            "terminal paging produced a false liveness claim: {text}"
        );
        assert!(text.contains("captured output"));
    }

    const PAGE: usize = 64 * 1024;
    const BUDGET_PAGES: usize = 6;
    /// The match sits inside the last of `BUDGET_PAGES` captured pages.
    const LAST_PAGE_MATCH: u64 = ((BUDGET_PAGES - 1) * PAGE + 100) as u64;
    /// Each page read (stdout and stderr per scan pass) sleeps this long, so a
    /// full drain takes about `BUDGET_PAGES * 2 * PAGE_DELAY`.
    const PAGE_DELAY: Duration = Duration::from_millis(150);

    /// An exited task with `BUDGET_PAGES` pages of stdout, watched by a primary
    /// call with a long `limit_ms` and a reply budget parsed from `deadline_ms`
    /// the way the transport parses it.
    fn budgeted_terminal_watch(client_window: Duration) -> (tempfile::TempDir, WatchJob) {
        let mut output = vec![b'x'; BUDGET_PAGES * PAGE];
        let at = LAST_PAGE_MATCH as usize;
        output[at..at + 11].copy_from_slice(b"FINAL-MATCH");
        let (dir, mut job) = terminal_watch_with_stdout(&output);
        let received_at = Instant::now();
        let wall_ms = 10_000;
        job.budget = ReplyBudget::from_clocks(
            received_at,
            &json!({ "deadline_ms": wall_ms + client_window.as_millis() as u64 }),
            received_at,
            wall_ms,
        );
        job.limit_ms = 30_000;
        (dir, job)
    }

    /// The exited-task fixture with its stdout replaced by `output`.
    fn terminal_watch_with_stdout(output: &[u8]) -> (tempfile::TempDir, WatchJob) {
        let (dir, job, _snapshot) = approved_terminal_watch_fixture();
        let ctx = context(dir.path(), dir.path());
        let layout = with_authenticated_principal(principal(dir.path()), || {
            let storage = crate::bash_background::task_storage_dir(&ctx);
            let session = crate::bash_background::persistence::session_tasks_dir(&storage, SESSION);
            crate::bash_background::persistence::resolve_task_layout(&session, TASK).unwrap()
        });
        std::fs::write(&layout.paths.stdout, output).unwrap();
        (dir, job)
    }

    /// Cut the front off the fixture's stdout the way the terminal cap does,
    /// keeping its last `retain` bytes.
    fn cut_fixture_stdout(dir: &tempfile::TempDir, retain: u64) -> u64 {
        let ctx = context(dir.path(), dir.path());
        with_authenticated_principal(principal(dir.path()), || {
            let storage = crate::bash_background::task_storage_dir(&ctx);
            let session = crate::bash_background::persistence::session_tasks_dir(&storage, SESSION);
            let layout =
                crate::bash_background::persistence::resolve_task_layout(&session, TASK).unwrap();
            crate::bash_background::persistence::replace_artifact_with_tail(
                &layout.paths,
                TaskArtifact::Stdout,
                retain,
            )
            .unwrap()
        })
    }

    /// An agent paging through output can hold an offset from before the front
    /// of the capture was removed. It gets the bytes it hasn't read that are
    /// still there, and every page says how many are gone.
    #[test]
    fn status_pages_after_a_cut_name_the_removed_bytes_and_continue() {
        use base64::Engine as _;
        let output: Vec<u8> = (0..3 * PAGE)
            .map(|at| {
                if at % 31 == 30 {
                    b'\n'
                } else {
                    b'a' + (at / 7 % 26) as u8
                }
            })
            .collect();
        let (dir, _job) = terminal_watch_with_stdout(&output);
        cut_fixture_stdout(&dir, 1024);
        let ctx = context(dir.path(), dir.path());
        let removed = output.len() - 1024;
        let first_full_line =
            removed + output[removed..].iter().position(|&b| b == b'\n').unwrap() + 1;
        for (offset, first) in [
            (0, removed),
            (24, removed + 24),
            (100_000, removed),
            (removed + 1000, removed + 1000),
            (output.len(), output.len()),
        ] {
            let reply = with_authenticated_principal(principal(dir.path()), || {
                crate::commands::bash_status::handle(
                    &RawRequest {
                        id: "page".into(),
                        command: "bash_status".into(),
                        lsp_hints: None,
                        session_id: Some(SESSION.into()),
                        params: json!({"task_id": TASK, "output_offset": offset}),
                    },
                    &ctx,
                )
            });
            let expected = &output[first.max(first_full_line)..];
            let content = base64::engine::general_purpose::STANDARD
                .decode(reply.data["output_chunk_base64"].as_str().unwrap())
                .unwrap();
            assert_eq!(content, expected, "offset {offset}");
            if first < first_full_line {
                assert!(reply.data["output_page_text"]
                    .as_str()
                    .unwrap()
                    .contains("left out here"));
            }
            assert_eq!(reply.data["output_next_offset"], 1024);
            assert_eq!(reply.data["output_has_more"], false);
            let rendered = crate::subc_format::format_response_with_context(
                "bash_status",
                &reply,
                &crate::subc_format::FormatContext::default(),
            );
            assert!(
                rendered.contains(&format!(
                    "\n[The first {removed} bytes of output were removed to limit its size; offsets count from what is left.]\noutput page (next "
                )),
                "offset {offset}: {rendered}"
            );
        }
    }

    /// Scan `job`'s output page by page until it matches or runs out.
    fn scan_to_end(
        job: &WatchJob,
        stdout: &mut StreamScan,
        stderr: &mut StreamScan,
    ) -> Option<(String, u64, Option<&'static str>)> {
        let snapshot = job
            .registry
            .observed_status(&job.task_id, &job.session, 0)
            .unwrap();
        for _ in 0..16 {
            let found = job.scan(job.pattern.as_ref().unwrap(), &snapshot, stdout, stderr);
            if found.is_some() || !(stdout.has_more || stderr.has_more) {
                return found;
            }
        }
        panic!("the scan never finished");
    }

    #[test]
    fn approved_watch_follows_a_capture_whose_front_is_cut_mid_scan() {
        // The match sits in output the watch has not read yet when the cap
        // removes the front of the file; the removed part is all output the
        // watch already read.
        let mut output = vec![b'x'; 4 * PAGE];
        output[3 * PAGE..3 * PAGE + 11].copy_from_slice(b"FINAL-MATCH");
        let (dir, mut job) = terminal_watch_with_stdout(&output);
        job.pattern = Some(literal_pattern("FINAL-MATCH"));
        let snapshot = job
            .registry
            .observed_status(&job.task_id, &job.session, 0)
            .unwrap();
        let mut stdout = StreamScan::default();
        let mut stderr = StreamScan::default();
        for _ in 0..2 {
            let found = job.scan(
                job.pattern.as_ref().unwrap(),
                &snapshot,
                &mut stdout,
                &mut stderr,
            );
            assert!(found.is_none(), "{found:?}");
        }
        assert_eq!(stdout.next, 2 * PAGE as u64);

        let removed = cut_fixture_stdout(&dir, (PAGE + PAGE + PAGE / 2) as u64);
        assert_eq!(removed, (PAGE + PAGE / 2) as u64);
        let found = scan_to_end(&job, &mut stdout, &mut stderr);
        assert_eq!(
            found,
            Some((
                "FINAL-MATCH".into(),
                (3 * PAGE) as u64 - removed,
                Some("stdout")
            )),
            "the watch must keep reading where it was, at its offset in the cut file"
        );
        assert!(!stdout.skipped);
    }

    #[test]
    fn approved_watch_reports_output_the_cap_removed_before_it_was_read() {
        let mut output = vec![b'x'; 4 * PAGE];
        // Read by nobody: the cap removes it while the watch is on page 2.
        output[2 * PAGE + 100..2 * PAGE + 111].copy_from_slice(b"FINAL-MATCH");
        let (dir, mut job) = terminal_watch_with_stdout(&output);
        job.pattern = Some(literal_pattern("FINAL-MATCH"));
        let mut snapshot = job
            .registry
            .observed_status(&job.task_id, &job.session, 0)
            .unwrap();
        let mut stdout = StreamScan::default();
        let mut stderr = StreamScan::default();
        for _ in 0..2 {
            assert!(job
                .scan(
                    job.pattern.as_ref().unwrap(),
                    &snapshot,
                    &mut stdout,
                    &mut stderr,
                )
                .is_none());
        }
        cut_fixture_stdout(&dir, PAGE as u64);
        assert_eq!(scan_to_end(&job, &mut stdout, &mut stderr), None);
        assert!(stdout.skipped, "the skipped output must be recorded");

        let mut waited = Waited {
            reason: WaitReason::Exited,
            elapsed_ms: 0,
            limit_ms: 1_000,
            matched: None,
            masked_match: None,
            scan_incomplete: false,
            read_failed: false,
            output_skipped: stdout.skipped,
        };
        let response = job.reply("cut", snapshot.clone(), &waited);
        assert_eq!(response.data["waited"]["scan_incomplete"], json!(true));
        assert_eq!(
            response.data["waited"]["scan_incomplete_reason"],
            json!("output_dropped")
        );
        let text = job.render(&snapshot, &waited);
        assert!(
            text.contains(OUTPUT_DROPPED_SCAN_INCOMPLETE),
            "a cut needs its own sentence: {text}"
        );
        assert!(
            !text.contains(REGEX_WINDOW_SCAN_INCOMPLETE),
            "the regex window sentence does not describe a cut: {text}"
        );
        let slot = crate::capture::Slot::new(256);
        capture::store(&slot, &mut snapshot, &mut waited);
        let Some(crate::capture::Facts::BashWatch(facts)) = slot.take() else {
            panic!("the exited watch must capture its scan result");
        };
        assert_eq!(facts.watch_end, "finished");
        assert!(facts.scan_incomplete && facts.output_dropped);
        assert!(facts.matched.is_none());
    }

    #[test]
    fn a_watch_reports_output_the_cap_removed_before_it_began() {
        let mut output = vec![b'x'; 2 * PAGE];
        output[100..111].copy_from_slice(b"FINAL-MATCH");
        output[2 * PAGE - 4..].copy_from_slice(b"KEPT");
        let (dir, mut job) = terminal_watch_with_stdout(&output);
        let removed = cut_fixture_stdout(&dir, PAGE as u64);
        assert_eq!(removed, PAGE as u64);

        job.pattern = Some(literal_pattern("FINAL-MATCH"));
        let waited = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        assert!(matches!(waited.reason, WaitReason::Exited));
        assert!(waited.matched.is_none(), "{:?}", waited.matched);
        assert!(
            waited.output_skipped,
            "a match in the removed output was never checked"
        );

        // What the cap kept is still scanned from its first byte.
        job.pattern = Some(literal_pattern("KEPT"));
        let waited = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        assert_eq!(
            waited.matched,
            Some(("KEPT".into(), PAGE as u64 - 4, Some("stdout")))
        );
    }

    fn regex_pattern(source: &str) -> WaitPattern {
        match parse_pattern(Some(&json!({ "regex": source }))) {
            Ok(Some(pattern)) => pattern,
            _ => panic!("test regex {source:?} must parse"),
        }
    }

    /// Runs a full terminal watch of `output` for a regex pattern.
    fn watch_exited_output(output: &[u8], source: &str) -> Waited {
        let (_dir, mut job) = terminal_watch_with_stdout(output);
        job.pattern = Some(regex_pattern(source));
        job.wait(&crate::executor::JobCancellation::new()).unwrap()
    }

    /// `head` ends exactly at the first page boundary and `tail` follows it.
    fn across_first_page(head: &[u8], tail: &[u8]) -> Vec<u8> {
        let mut output = vec![b'.'; PAGE - head.len()];
        output.extend_from_slice(head);
        output.extend_from_slice(tail);
        output
    }

    #[test]
    fn approved_end_anchor_at_page_boundary_is_not_a_match_when_output_continues() {
        let output = across_first_page(b"READY", b"-NOT\n");
        let waited = watch_exited_output(&output, "READY$");
        assert!(
            matches!(waited.reason, WaitReason::Exited),
            "READY$ falsely matched at a page edge: {:?}",
            waited.matched
        );
        assert!(waited.matched.is_none());
    }

    #[test]
    fn approved_text_end_anchor_at_page_boundary_is_not_a_match_when_output_continues() {
        let output = across_first_page(b"READY", b"-NOT\n");
        let waited = watch_exited_output(&output, r"READY\z");
        assert!(waited.matched.is_none(), "{:?}", waited.matched);
        // The same anchor still matches at the true end of the output.
        let waited = watch_exited_output(&across_first_page(b"READY", b""), r"READY\z");
        assert_eq!(
            waited.matched,
            Some(("READY".into(), (PAGE - 5) as u64, Some("stdout")))
        );
    }

    #[test]
    fn approved_word_boundary_at_page_boundary_is_not_a_match_when_the_word_continues() {
        let output = across_first_page(b" READY", b"NESS\n");
        let waited = watch_exited_output(&output, r"\bREADY\b");
        assert!(waited.matched.is_none(), "{:?}", waited.matched);
        // A real word boundary just past the page edge is still found.
        let output = across_first_page(b" READY", b" now\n");
        let waited = watch_exited_output(&output, r"\bREADY\b");
        assert_eq!(
            waited.matched,
            Some(("READY".into(), (PAGE - 5) as u64, Some("stdout")))
        );
    }

    #[test]
    fn word_boundary_is_deferred_before_a_split_utf8_character() {
        let output = across_first_page(b"\n caf\xc3", b"\xa9\n");
        let short_word = r"\bcaf\b";
        assert!(!regex_pattern(short_word).regex().is_match(&output));
        assert!(watch_exited_output(&output, short_word).matched.is_none());
        assert_eq!(
            watch_exited_output(&output, r"\bcafé\b").matched,
            Some(("café".into(), (PAGE - 4) as u64, Some("stdout")))
        );
    }

    /// Three pages: `before` ends the first 64 KiB page, the second page
    /// starts with `head` and is padded to a full page, and `tail` is on the
    /// third page. After the second page is scanned the window is trimmed to
    /// start exactly at `head`.
    fn trimmed_start_output(before: u8, head: &[u8], tail: &[u8]) -> Vec<u8> {
        let mut output = vec![b'x'; PAGE - 1];
        output.push(before);
        output.extend_from_slice(head);
        output.extend(std::iter::repeat_n(b'y', PAGE - head.len()));
        output.extend_from_slice(tail);
        output
    }

    #[test]
    fn approved_line_anchor_at_a_trimmed_window_start_sees_the_real_preceding_byte() {
        let pattern = r"^READY[\s\S]*tail";
        let output = trimmed_start_output(b'x', b"READY", b"tail\n");
        let waited = watch_exited_output(&output, pattern);
        assert!(
            waited.matched.is_none(),
            "^ matched at a trimmed start that follows 'x': {:?}",
            waited.matched
        );
        let output = trimmed_start_output(b'\n', b"READY", b"tail\n");
        let waited = watch_exited_output(&output, pattern);
        assert_eq!(waited.matched.map(|found| found.1), Some(PAGE as u64));
    }

    #[test]
    fn approved_word_boundary_at_a_trimmed_window_start_sees_the_real_preceding_byte() {
        let pattern = r"\bREADY[\s\S]*tail";
        let output = trimmed_start_output(b'x', b"READY", b"tail\n");
        let waited = watch_exited_output(&output, pattern);
        assert!(waited.matched.is_none(), "{:?}", waited.matched);
        let output = trimmed_start_output(b' ', b"READY", b"tail\n");
        let waited = watch_exited_output(&output, pattern);
        assert_eq!(waited.matched.map(|found| found.1), Some(PAGE as u64));
    }

    #[test]
    fn approved_end_anchor_held_at_a_page_edge_is_found_when_the_next_page_starts_a_line() {
        let mut output = across_first_page(b"READY", b"\n");
        output.extend(std::iter::repeat_n(b'z', PAGE - 1));
        let waited = watch_exited_output(&output, "READY$");
        assert_eq!(
            waited.matched,
            Some(("READY".into(), (PAGE - 5) as u64, Some("stdout")))
        );
    }

    #[test]
    fn approved_open_ended_held_match_does_not_pin_the_engine_scan_buffer() {
        // BEGIN[\s\S]* reaches the end of every page, so it is held on each
        // one. The cut after each page depends only on the buffer length,
        // never on the held match, so the buffer stays bounded.
        let mut output = b"BEGIN".to_vec();
        output.extend(std::iter::repeat_n(b'x', 8 * PAGE));
        let (_dir, mut job) = terminal_watch_with_stdout(&output);
        job.pattern = Some(regex_pattern(r"BEGIN[\s\S]*"));
        let snapshot = job
            .registry
            .observed_status(&job.task_id, &job.session, 0)
            .unwrap();
        let mut stdout = StreamScan::default();
        let mut stderr = StreamScan::default();
        for _ in 0..9 {
            let found = job.scan(
                job.pattern.as_ref().unwrap(),
                &snapshot,
                &mut stdout,
                &mut stderr,
            );
            assert!(found.is_none(), "{found:?}");
            assert!(
                stdout.buffer.len() <= PAGE + REGEX_SCAN_CONTEXT_BYTES,
                "scan buffer grew to {} bytes",
                stdout.buffer.len()
            );
        }
        let (waited, text) = exited_watch_text(&output, regex_pattern(r"BEGIN[\s\S]*"));
        assert!(waited.matched.is_none());
        assert!(waited.scan_incomplete, "{text}");
        assert!(text.contains(REGEX_WINDOW_SCAN_INCOMPLETE), "{text}");
    }

    #[test]
    fn approved_regex_match_straddling_two_pages_is_found_once_at_its_offset() {
        let output = across_first_page(b"BOUND", b"ARY-7\nmore\nBOUNDARY-8\n");
        let waited = watch_exited_output(&output, r"BOUNDARY-\d");
        assert_eq!(
            waited.matched,
            Some(("BOUNDARY-7".into(), (PAGE - 5) as u64, Some("stdout")))
        );
    }

    /// A full terminal watch of `output` for `pattern`, with its rendered text.
    fn exited_watch_text(output: &[u8], pattern: WaitPattern) -> (Waited, String) {
        let (_dir, mut job) = terminal_watch_with_stdout(output);
        job.pattern = Some(pattern);
        let waited = job.wait(&crate::executor::JobCancellation::new()).unwrap();
        let snapshot = job
            .registry
            .observed_status(&job.task_id, &job.session, 0)
            .unwrap();
        let text = job.render(&snapshot, &waited);
        (waited, text)
    }

    fn literal_pattern(text: &str) -> WaitPattern {
        match parse_pattern(Some(&json!(text))) {
            Ok(Some(pattern)) => pattern,
            _ => panic!("literal {text:?} must parse"),
        }
    }

    #[test]
    fn approved_regex_match_longer_than_window_reports_incomplete_not_no_match() {
        let mut output = b"BEGIN\n".to_vec();
        output.extend(std::iter::repeat_n(b'x', 200 * 1024));
        output.extend_from_slice(b"\nEND\n");
        let (waited, text) = exited_watch_text(&output, regex_pattern(r"BEGIN[\s\S]*END"));
        assert!(matches!(waited.reason, WaitReason::Exited));
        assert!(waited.matched.is_none());
        assert!(
            waited.scan_incomplete,
            "a 200 KiB match was ruled out by a 64 KiB window"
        );
        assert!(!waited.output_skipped, "{text}");
        assert!(text.contains(REGEX_WINDOW_SCAN_INCOMPLETE), "{text}");
        assert!(
            !text.contains(OUTPUT_DROPPED_SCAN_INCOMPLETE),
            "the cut sentence does not describe a window drop: {text}"
        );
    }

    #[test]
    fn approved_absent_regex_is_incomplete_only_when_the_window_dropped_bytes() {
        let large = vec![b'x'; 200 * 1024];
        let (waited, text) = exited_watch_text(&large, regex_pattern("NEVER"));
        assert!(waited.matched.is_none());
        assert!(waited.scan_incomplete, "{text}");
        assert!(text.contains(REGEX_WINDOW_SCAN_INCOMPLETE), "{text}");

        let small = vec![b'x'; 1024];
        let (waited, text) = exited_watch_text(&small, regex_pattern("NEVER"));
        assert!(matches!(waited.reason, WaitReason::Exited));
        assert!(!waited.scan_incomplete, "{text}");
        assert!(!text.contains("incomplete"), "{text}");

        // A literal keeps an exact tail, so dropping bytes loses nothing.
        let (waited, text) = exited_watch_text(&large, literal_pattern("NEVER"));
        assert!(!waited.scan_incomplete, "{text}");
        assert!(!text.contains("incomplete"), "{text}");
    }

    /// Runs the wait on its own thread with slowed page reads. The hard
    /// deadline keeps a wait that ignores its budget from hanging the suite.
    fn wait_with_slow_pages(job: WatchJob) -> (WatchJob, Waited) {
        wait_with_page_delay(job, PAGE_DELAY)
    }

    fn wait_with_page_delay(job: WatchJob, page_delay: Duration) -> (WatchJob, Waited) {
        wait_with_page_delay_and_access_budget(job, page_delay, None)
    }

    fn wait_with_page_delay_and_access_budget(
        job: WatchJob,
        page_delay: Duration,
        access_budget: Option<Duration>,
    ) -> (WatchJob, Waited) {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _io = crate::bounded_io::enter(access_budget.map(|duration| {
                crate::bounded_io::Budget::after(Duration::from_secs(30))
                    .with_access_budget(duration)
            }));
            aft_engine::test_bridge::bash_remote::bash_background::registry::ARTIFACT_PAGE_DELAY
                .with(|delay| delay.set(Some(page_delay)));
            let waited = job.wait(&crate::executor::JobCancellation::new());
            let _ = tx.send((job, waited));
        });
        // The hard deadline must outlast the longest reply budget a test gives
        // its watch (20 s), or a slow runner trips this guard while the watch
        // is still inside its own budget.
        let (job, waited) = rx
            .recv_timeout(Duration::from_secs(60))
            .expect("watch did not answer within the test's hard deadline");
        (job, waited.expect("watch was not cancelled"))
    }

    #[test]
    fn approved_terminal_drain_answers_within_short_reply_budget() {
        use std::sync::atomic::AtomicU64;

        static ELAPSED_MS: AtomicU64 = AtomicU64::new(0);
        let (_dir, mut job) = budgeted_terminal_watch(Duration::from_secs(1));
        // Freeze the watch loop's clock so only the real filesystem timeout can
        // stop the drain. The injected read exceeds the 500 ms reply cutoff but
        // would finish within the default filesystem access cap.
        job.budget = job.budget.with_manual_clock(&ELAPSED_MS);
        let (job, waited) = wait_with_page_delay(job, Duration::from_millis(1_200));
        assert_eq!(waited.limit_ms, 500);
        assert_eq!(waited.elapsed_ms, 0);
        assert!(
            matches!(waited.reason, WaitReason::Timeout),
            "the page read must time out at the reply cutoff"
        );
        assert!(waited.matched.is_none());
        let snapshot = job
            .registry
            .observed_status(&job.task_id, &job.session, 0)
            .unwrap();
        let text = job.render(&snapshot, &waited);
        assert!(
            text.contains("task already exited; the pattern scan is incomplete"),
            "{text}"
        );
        assert!(!text.contains("still running"), "{text}");
        // An unfinished scan must not read as a completed scan that found nothing.
        assert!(!text.contains("without match"), "{text}");
        assert!(!text.contains("task exited ("), "{text}");
    }

    #[test]
    fn approved_terminal_drain_finds_last_page_match_within_long_reply_budget() {
        let (_dir, job) = budgeted_terminal_watch(Duration::from_secs(20));
        let (_job, waited) = wait_with_slow_pages(job);
        assert!(matches!(waited.reason, WaitReason::Matched));
        assert_eq!(
            waited.matched,
            Some(("FINAL-MATCH".into(), LAST_PAGE_MATCH, Some("stdout")))
        );
    }

    #[test]
    fn approved_terminal_drain_access_timeout_keeps_scan_incomplete() {
        let (_dir, job) = budgeted_terminal_watch(Duration::from_secs(20));
        let (job, waited) = wait_with_page_delay_and_access_budget(
            job,
            Duration::from_millis(150),
            Some(Duration::from_millis(50)),
        );
        assert!(
            Instant::now() < job.budget.deadline,
            "the filesystem access cap, not the reply deadline, must end the read"
        );
        assert!(matches!(waited.reason, WaitReason::Timeout));
        assert!(waited.matched.is_none());
        let snapshot = job
            .registry
            .observed_status(&job.task_id, &job.session, 0)
            .unwrap();
        let text = job.render(&snapshot, &waited);
        assert!(
            text.contains("task already exited; the pattern scan is incomplete"),
            "{text}"
        );
        assert!(!text.contains("without match"), "{text}");
        assert!(!text.contains("task exited ("), "{text}");
    }

    #[test]
    fn terminal_watch_marks_a_missing_capture_read_incomplete() {
        let (_dir, job, _) = approved_terminal_watch_fixture();
        let watch = || job.wait(&crate::executor::JobCancellation::new()).unwrap();
        let control = watch();
        assert_eq!(control.matched.as_ref().unwrap().1, PAGE as u64 - 2);
        let session =
            crate::bash_background::persistence::session_tasks_dir(&job.storage_dir, SESSION);
        let layout =
            crate::bash_background::persistence::resolve_task_layout(&session, TASK).unwrap();
        let stdout = &layout.paths.stdout;
        let saved = stdout.with_extension("saved");
        std::fs::rename(stdout, &saved).unwrap();
        let waited = watch();
        std::fs::rename(&saved, stdout).unwrap();
        let snapshot = job.observed_status(PREVIEW_BYTES).unwrap();
        let reply = job.reply("watch", snapshot, &waited);
        assert_eq!(watch().matched, control.matched);
        assert_eq!(reply.data["waited"]["reason"], "exited");
        assert_eq!(reply.data["waited"]["scan_incomplete"], true);
        assert!(reply.data["waited"]["scan_incomplete_reason"].is_null());
        assert!(reply.data["output"]
            .as_str()
            .unwrap()
            .contains(TERMINAL_SCAN_INCOMPLETE));
    }

    async fn watch_with_deadline(ctx: Arc<AppContext>, request: RawRequest) -> Response {
        watch_with_wait_deadline(ctx, request, Duration::from_secs(3)).await
    }

    async fn watch_with_wait_deadline(
        ctx: Arc<AppContext>,
        request: RawRequest,
        deadline: Duration,
    ) -> Response {
        let worker = principal(ctx.config().project_root.as_deref().unwrap());
        let wake = crate::response_finalize::DeferredResponseWake::default();
        let producer_wake = wake.clone();
        let producer_ctx = Arc::clone(&ctx);
        tokio::time::timeout(deadline, async move {
            let outcome = tokio::task::spawn_blocking(move || {
                let _wake = producer_wake.install();
                with_authenticated_principal(worker, || handle_deferred(&request, producer_ctx))
            })
            .await
            .unwrap();
            match outcome {
                DispatchOutcome::Immediate(response) => response,
                DispatchOutcome::Deferred(mut pending) => {
                    // The completion signal, not sleeps or repeated polling,
                    // proves the watch answered well before its 30-minute window.
                    wake.notified().await;
                    (pending.poll)(&ctx).expect("response queued before completion wake")
                }
            }
        })
        .await
        .expect("worker watch must answer before the test deadline, not its 30-minute window")
    }

    fn persist_failed_task(ctx: &AppContext) {
        let worker = principal(ctx.config().project_root.as_deref().unwrap());
        with_authenticated_principal(worker, || {
            let project = ctx.config().project_root.clone().unwrap();
            let storage = crate::bash_background::task_storage_dir(ctx);
            let resolved = create_task_layout(&storage, SESSION, TASK).unwrap();
            let mut metadata = PersistedTask::starting(
                TASK.into(),
                SESSION.into(),
                "exit 1".into(),
                project.clone(),
                Some(project),
                None,
                false,
                false,
            );
            metadata.mark_terminal(BgTaskStatus::Failed, Some(1), None);
            metadata.completion_has_secret_placeholders = Some(false);
            metadata.completion_has_env_secrets = Some(false);
            metadata.completion_has_non_ticket_env_secrets = Some(false);
            write_task_at(&resolved, &metadata).unwrap();
            std::fs::write(&resolved.paths.stdout, "durable worker output\n").unwrap();
            std::fs::write(&resolved.paths.stderr, "").unwrap();
            std::fs::write(&resolved.paths.exit, "1\n").unwrap();
        });
    }

    #[tokio::test]
    async fn worker_watch_unknown_task_does_not_wait_for_window() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let response = watch_with_deadline(
            context(project.path(), storage.path()),
            request(TASK, SESSION),
        )
        .await;
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "task_not_found");
    }

    #[tokio::test]
    async fn bash_watch_unknown_id_reply_is_one_line_naming_bash() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let response = watch_with_deadline(
            context(project.path(), storage.path()),
            request(TASK, SESSION),
        )
        .await;
        assert_eq!(response.data["code"], "task_not_found", "{response:?}");
        let message = response.data["message"].as_str().unwrap();
        assert_eq!(
            message,
            format!("background task not found: {TASK}. This session has no record of it (a record can be lost across an AFT restart). To run a command, use `bash`.")
        );
        assert!(!message.contains('\n'), "{message:?}");
    }

    #[tokio::test]
    async fn worker_watch_recovers_terminal_task_before_configure_replay() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let old = context(project.path(), storage.path());
        persist_failed_task(&old);
        old.bash_background().detach();
        let restarted = context(project.path(), storage.path());
        assert!(restarted
            .bash_background()
            .observed_status(TASK, SESSION, 0)
            .is_none());
        let response = watch_with_deadline(restarted, request(TASK, SESSION)).await;
        assert!(
            response.success,
            "durable task must be recovered: {response:?}"
        );
        assert_eq!(response.data["status"], "failed");
        assert_eq!(response.data["exit_code"], 1);
        assert!(response.data["output"]
            .as_str()
            .unwrap()
            .contains("durable worker output"));
        assert_eq!(response.data["waited"]["reason"], "exited");
    }

    #[tokio::test]
    async fn terminal_watch_uses_the_cargo_completion_preview() {
        let response = watch_synthetic_cargo_failure(false).await;
        let text = response.data["output"].as_str().unwrap();
        assert!(text.matches("Compiling fixture-dependency").count() < 60);
        assert!(text.contains("assertion `left == right` failed"), "{text}");
        assert_eq!(response.data["output_truncated"], true);
        assert!(text.contains(response.data["output_path"].as_str().unwrap()));
        assert!(text.contains(response.data["stderr_path"].as_str().unwrap()));
    }

    #[tokio::test]
    async fn terminal_watch_keeps_the_cargo_compressor_result() {
        let response = watch_synthetic_cargo_failure(true).await;
        let text = response.data["output"].as_str().unwrap();
        assert!(!text.contains("Compiling fixture-dependency"), "{text}");
        assert!(text.contains("assertion `left == right` failed"), "{text}");
        assert!(
            text.contains("test result: FAILED. 0 passed; 1 failed"),
            "{text}"
        );
    }

    async fn watch_synthetic_cargo_failure(enable_compressor: bool) -> Response {
        use crate::bash_background::persistence::{
            read_task_at, resolve_task_layout, session_tasks_dir,
        };

        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), storage.path());
        persist_failed_task(&ctx);
        let layout = with_authenticated_principal(principal(project.path()), || {
            let storage = crate::bash_background::task_storage_dir(&ctx);
            resolve_task_layout(&session_tasks_dir(&storage, SESSION), TASK).unwrap()
        });
        let mut metadata = read_task_at(&layout).unwrap();
        metadata.command = "cargo test".into();
        metadata.compressed = true;
        write_task_at(&layout, &metadata).unwrap();
        let verdict =
            "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out";
        let stdout = format!("running 1 test\ntest fixture ... FAILED\n\nfailures:\n\n---- fixture stdout ----\nthread 'fixture' panicked at src/lib.rs:1:1:\nassertion `left == right` failed\nleft: 1\nright: 2\n\nfailures:\n    fixture\n\n{verdict}\n");
        let stderr = "   Compiling fixture-dependency v0.1.0\n".repeat(340)
            + "    Finished `test` profile [unoptimized + debuginfo] target(s) in 4m 14s\nerror: test failed, to rerun pass `--lib`\n";
        std::fs::write(&layout.paths.stdout, stdout).unwrap();
        std::fs::write(&layout.paths.stderr, stderr).unwrap();
        if enable_compressor {
            let filters = ctx.shared_filter_registry();
            ctx.bash_background()
                .set_compressor_with_exit_code(move |command, output, exit| {
                    crate::compress::compress_with_registry_exit_code(
                        command,
                        &output,
                        exit,
                        &filters.read().unwrap(),
                    )
                });
        }
        let response = watch_with_deadline(ctx, request(TASK, SESSION)).await;
        assert_eq!(response.data["waited"]["reason"], "exited", "{response:?}");
        response
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_watch_fences_completion_until_reply_finalization() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), storage.path());
        let spawn: RawRequest = serde_json::from_value(json!({
            "id":"start-watch", "command":"bash", "session_id":SESSION,
            "worker_session":true,
            "params":{"command":"sleep 30", "background":true, "timeout":30_000},
        }))
        .unwrap();
        let launched = crate::commands::bash::handle(&spawn, &ctx);
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap();
        let registry = ctx.bash_background();
        let signal = Arc::new(YieldSignal::default());
        let req = request(task, SESSION);
        let budget = ReplyBudget::from_envelope(Instant::now(), &req.params);
        let wake = crate::response_finalize::DeferredResponseWake::default();
        let DispatchOutcome::Deferred(mut pending) = ({
            let _wake = wake.install();
            handle_deferred_yieldable(&req, ctx.clone(), budget, false, Some(signal.clone()), None)
        }) else {
            panic!("expected a deferred watch")
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            while !restart::reserve_watch_hold(&signal) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        restart::clear_watch_hold(&signal);
        assert!(registry.kill(task, SESSION).is_ok());
        tokio::time::timeout(Duration::from_secs(5), wake.notified())
            .await
            .unwrap();
        let mut response = (pending.poll)(&ctx).unwrap();
        assert_eq!(response.data["status"], "killed", "{response:?}");
        assert!(
            !registry.has_completions_for_session(Some(SESSION)),
            "completion was published before the watch reply"
        );
        let mut text = response.data["output"].as_str().unwrap().to_owned();
        crate::response_finalize::finalize_tool_response(
            &mut response,
            &mut text,
            &ctx,
            SESSION,
            "bash_watch",
            true,
        );
        assert!(response.data.get("bg_completions").is_none());
    }

    #[tokio::test]
    async fn worker_watch_recovery_does_not_adopt_another_session() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), storage.path());
        persist_failed_task(&ctx);
        let response = watch_with_deadline(Arc::clone(&ctx), request(TASK, "other-worker")).await;
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "task_not_found");
        assert!(ctx
            .bash_background()
            .observed_status(TASK, SESSION, 0)
            .is_none());
    }

    #[test]
    fn observation_of_erased_watch_does_not_capture_task_facts() {
        use aft_engine::test_bridge::bash_remote::registry_support::{
            insert_terminal_piped_task, register_unpersisted_watch,
        };

        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), dir.path());
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        ctx.set_db(db.clone());
        let registry = ctx.bash_background();
        registry.set_db_pool(db.clone());
        registry.set_harness(Harness::Opencode);
        let _launch = crate::bash_background::shell_metadata::enter(
            crate::bash_background::shell_metadata::ShellCall {
                description: Some("private description".into()),
                session: "session".into(),
                call_id: None,
                kind: "bash".into(),
            },
        );
        let (id, _task) = insert_terminal_piped_task(
            registry,
            &dir,
            "private command",
            "private output",
            "",
            false,
        );
        register_unpersisted_watch(
            registry,
            id.clone(),
            crate::bash_background::watches::WatchPattern::Substring("never emitted".into()),
            false,
        );
        crate::db::bash_tasks::delete_bash_task(&db.lock().unwrap(), "opencode", "session", &id)
            .unwrap();
        assert!(registry.has_erased_watch_reference(&id));

        let slot = crate::capture::Slot::new(256);
        let _capture = crate::capture::enter(Some(slot.clone()));
        let DispatchOutcome::Immediate(response) = handle_deferred_with_observation_only(
            &request(&id, "session"),
            ctx,
            Instant::now().into(),
            true,
        ) else {
            panic!("a tombstoned watch must be refused before waiting");
        };
        assert!(!response.success);
        assert_eq!(response.data["code"], "task_erased");
        assert!(!response.data.to_string().contains("private"));
        assert!(slot.take().is_none());
    }

    #[tokio::test]
    async fn bash_watch_facts_mask_even_a_match_inside_a_secret() {
        use aft_engine::test_bridge::bash_remote::registry_support::{
            insert_terminal_piped_task, with_secret,
        };

        let dir = tempfile::tempdir().unwrap();
        let ctx = context(dir.path(), dir.path());
        let secret = "left-half-hidden-watch-right-half";
        let (id, task) = insert_terminal_piped_task(
            ctx.bash_background(),
            &dir,
            &format!("echo {secret}"),
            &format!("prefix {secret} suffix\n"),
            "",
            false,
        );
        with_secret(&task, secret);
        let mut req = request(&id, "session");
        req.params["pattern"] = json!("hidden-watch");
        let wake = crate::response_finalize::DeferredResponseWake::default();
        let slot = crate::capture::Slot::new(256);
        let outcome = {
            let _capture = crate::capture::enter(Some(slot.clone()));
            let _wake = wake.install();
            handle_deferred(&req, ctx.clone())
        };
        let DispatchOutcome::Deferred(mut pending) = outcome else {
            panic!("the authorized watch must run");
        };
        tokio::time::timeout(Duration::from_secs(10), wake.notified())
            .await
            .unwrap();
        let reply = (pending.poll)(&ctx).unwrap();
        assert_eq!(reply.data["waited"]["match"], "hidden-watch");
        let Some(crate::capture::Facts::BashWatch(facts)) = slot.take() else {
            panic!("the admitted watch must write facts");
        };
        let matched = facts
            .matched
            .expect("the scan has the secret's full context");
        assert_eq!(matched.text, aft_base::log_redact::SECRET_PLACEHOLDER);
        assert_eq!(matched.offset, 17);
        assert_eq!(matched.stream, Some("stdout"));
        assert!(!facts.command.unwrap().contains(secret));
    }

    fn params(value: Value) -> BashWatchParams {
        serde_json::from_value(value).unwrap()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_watch_replies_before_short_client_deadline() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), storage.path());
        let spawn: RawRequest = serde_json::from_value(json!({
            "id":"start-watch-deadline", "command":"bash", "session_id":SESSION,
            "worker_session":true,
            "params":{"command":"sleep 60", "background":true,"timeout":120_000},
        }))
        .unwrap();
        let launched = with_authenticated_principal(principal(project.path()), || {
            crate::commands::bash::handle(&spawn, &ctx)
        });
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap();
        struct StopTask(crate::bash_background::BgTaskRegistry, String);
        impl Drop for StopTask {
            fn drop(&mut self) {
                let _ = self.0.kill(&self.1, SESSION);
            }
        }
        let _stop = StopTask(ctx.bash_background().clone(), task.into());
        let mut watch = request(task, SESSION);
        let worker = principal(project.path());
        let wake = crate::response_finalize::DeferredResponseWake::default();
        let _wake = wake.install();
        watch.params["deadline_ms"] = json!(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64
                + 800
        );
        let started = Instant::now();
        let watchdog = Duration::from_secs(5);
        // Dispatch on the test thread so Tokio blocking-pool startup is not
        // charged to the watch. Check delivery separately from the precise
        // cutoff, which the paused-clock poll test checks without scheduling noise.
        let response = tokio::time::timeout(watchdog, async {
            match with_authenticated_principal(worker, || handle_deferred(&watch, Arc::clone(&ctx)))
            {
                DispatchOutcome::Immediate(response) => response,
                DispatchOutcome::Deferred(mut pending) => {
                    wake.notified().await;
                    (pending.poll)(&ctx).expect("response queued before completion wake")
                }
            }
        })
        .await
        .expect("worker watch must answer before the test deadline, not its 30-minute window");
        let elapsed = started.elapsed();
        assert!(
            elapsed < watchdog,
            "worker watch missed the delivery watchdog: elapsed={elapsed:?}"
        );
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "running", "{response:?}");
        assert_eq!(response.data["waited"]["reason"], "timeout", "{response:?}");
        assert!(response.data["output"]
            .as_str()
            .unwrap()
            .to_ascii_lowercase()
            .contains("still running"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_watch_explicit_timeout_is_clamped_to_configured_cap() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), storage.path());
        ctx.update_config(|config| config.bash.worker_wait_max_ms = 1_000);
        let spawn: RawRequest = serde_json::from_value(json!({
            "id":"start-watch-cap", "command":"bash", "session_id":SESSION,
            "worker_session":true,
            "params":{"command":"sleep 60", "background":true, "timeout":120_000},
        }))
        .unwrap();
        let launched = with_authenticated_principal(principal(project.path()), || {
            crate::commands::bash::handle(&spawn, &ctx)
        });
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap();
        struct StopTask(crate::bash_background::BgTaskRegistry, String);
        impl Drop for StopTask {
            fn drop(&mut self) {
                let _ = self.0.kill(&self.1, SESSION);
            }
        }
        let _stop = StopTask(ctx.bash_background().clone(), task.into());
        let started = Instant::now();
        let response = watch_with_wait_deadline(
            Arc::clone(&ctx),
            request(task, SESSION),
            Duration::from_secs(20),
        )
        .await;
        let elapsed = started.elapsed();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "running", "{response:?}");
        assert_eq!(response.data["waited"]["reason"], "timeout", "{response:?}");
        assert!(
            elapsed >= Duration::from_millis(800) && elapsed < Duration::from_secs(20),
            "{elapsed:?}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn worker_watch_recovers_running_task_started_before_restart() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let old = context(project.path(), storage.path());
        let spawn: RawRequest = serde_json::from_value(json!({
            "id": "start-before-restart", "command": "bash", "session_id": SESSION,
            "worker_session": true,
            "params": {"command": "printf restart-ready; sleep 30", "background": true, "timeout": 10000, "compressed": false},
        })).unwrap();
        let launched = with_authenticated_principal(principal(project.path()), || {
            crate::commands::bash::handle(&spawn, &old)
        });
        assert!(launched.success, "{launched:?}");
        let task_id = launched.data["task_id"].as_str().unwrap().to_string();
        let paths = old
            .bash_background()
            .task_json_path(&task_id, SESSION)
            .unwrap();
        let metadata = crate::bash_background::persistence::read_task(&paths).unwrap();
        // Always stop the real fixture child, including a baseline/mutation
        // failure that leaves the restarted registry unable to address it.
        struct StopChild(i32);
        impl Drop for StopChild {
            fn drop(&mut self) {
                let _ = aft_base::process::terminate_pgid(self.0, None);
            }
        }
        let _stop = StopChild(metadata.pgid.unwrap());
        old.bash_background().detach();
        let restarted = context(project.path(), storage.path());
        let mut watch = request(&task_id, SESSION);
        watch.params["pattern"] = json!("restart-ready");
        let response = watch_with_deadline(Arc::clone(&restarted), watch).await;
        assert!(
            response.success,
            "live task must be recovered: {response:?}"
        );
        assert_eq!(response.data["status"], "running");
        assert_eq!(response.data["waited"]["reason"], "matched");
        let killed = restarted.bash_background().kill(&task_id, SESSION).unwrap();
        assert_eq!(killed.info.status, BgTaskStatus::Killed);
        let finished = watch_with_deadline(restarted, request(&task_id, SESSION)).await;
        assert!(finished.success, "{finished:?}");
        assert_eq!(finished.data["status"], "killed");
        assert_eq!(finished.data["waited"]["reason"], "exited");
    }

    #[test]
    fn wait_limits_follow_the_role_like_the_plugins() {
        let hints = crate::bash_background::BashHintNames::CATALOG;
        let limit =
            |value, worker| effective_wait_ms(&params(value), worker, 1_800_000, 120_000, hints);
        assert_eq!(limit(json!({}), true), Ok(1_800_000));
        assert_eq!(limit(json!({"timeout_ms": 5_000}), true), Ok(5_000));
        assert_eq!(
            limit(json!({"timeout_ms": 1_000, "background": true}), true),
            Ok(1_800_000)
        );
        assert_eq!(limit(json!({}), false), Ok(30_000));
        assert_eq!(limit(json!({"timeout_ms": 90_000}), false), Ok(90_000));
        // A primary's timeout above the session cap waits up to the cap
        // instead of refusing the call.
        assert_eq!(limit(json!({"timeout_ms": 200_000}), false), Ok(120_000));
        assert_eq!(limit(json!({"timeout_ms": 600_000}), false), Ok(120_000));
        assert_eq!(limit(json!({"timeout_ms": 600_000}), true), Ok(600_000));
        // Outside the schema range stays refused, naming the schema maximum.
        assert_eq!(limit(json!({"timeout_ms": 2_000_000}), false).unwrap_err(),
            "timeoutMs must be an integer from 1 to 1800000; omit it if you do not need a specific duration.");
        assert_eq!(
            limit(json!({"timeout_ms": 2_000_000}), true).unwrap_err(),
            "timeoutMs must be an integer from 1 to 1800000"
        );
        for bad in [json!({"timeout_ms": 0}), json!({"timeout_ms": "abc"})] {
            assert!(limit(bad.clone(), false).is_err());
            assert!(limit(bad, true).is_err());
        }
        assert!(limit(json!({"timeout_ms": 1_800_001}), true).is_err());
    }

    #[test]
    fn head_watch_defaults_and_background_requests_stay_within_sync_cap() {
        let hints = crate::bash_background::BashHintNames::CATALOG;
        for cap in [1_000, 120_000, 1_800_000] {
            for background in [false, true] {
                let defaults = params(json!({"background":background}));
                assert_eq!(
                    effective_wait_ms(&defaults, false, 3_600_000, cap, hints),
                    Ok(30_000.min(cap))
                );
                let explicit = params(json!({"background":background,"timeout_ms":cap}));
                assert_eq!(
                    effective_wait_ms(&explicit, false, 3_600_000, cap, hints),
                    Ok(cap)
                );
                if cap + 1 <= MAX_WATCH_TIMEOUT_MS {
                    // Above the session cap but inside the schema range: clamp.
                    let too_long = params(json!({"background":background,"timeout_ms":cap+1}));
                    assert_eq!(
                        effective_wait_ms(&too_long, false, 3_600_000, cap, hints),
                        Ok(cap)
                    );
                } else {
                    // Above the schema maximum stays refused, naming that maximum.
                    let too_long = params(json!({"background":background,"timeout_ms":cap+1}));
                    assert_eq!(effective_wait_ms(&too_long, false, 3_600_000, cap, hints).unwrap_err(),
                        format!("timeoutMs must be an integer from 1 to {MAX_WATCH_TIMEOUT_MS}; omit it if you do not need a specific duration."));
                }
            }
        }
    }

    #[test]
    fn worker_watch_at_cap_waits_for_a_nearby_kill_terminal() {
        assert_eq!(
            wait_limit_outcome(true, false, true, Some(Duration::from_secs(4)),),
            None,
            "a worker watch should keep waiting inside the handoff margin"
        );
        assert_eq!(
            wait_limit_outcome(true, true, true, Some(Duration::ZERO)),
            Some(WaitReason::Exited),
            "the timed-out task's terminal result ends the watch"
        );
    }

    #[test]
    fn substring_and_regex_buffers_keep_only_what_a_split_match_needs() {
        let substring = parse_pattern(Some(&json!("DONE"))).unwrap().unwrap();
        assert_eq!(substring.keep_from(10), 7);
        let regex = parse_pattern(Some(&json!({"regex": "a+"})))
            .unwrap()
            .unwrap();
        assert_eq!(regex.keep_from(10), 0);
        assert_eq!(
            regex.keep_from(REGEX_SCAN_WINDOW_BYTES + 5),
            5,
            "a regex keeps a 64 KB window"
        );
        assert!(parse_pattern(Some(&json!({"regex": "("}))).is_err());
        assert!(parse_pattern(Some(&json!(3))).is_err());
        assert!(parse_pattern(None).unwrap().is_none());
    }

    #[test]
    fn output_tail_keeps_the_last_twenty_lines() {
        let output: String = (1..=30).map(|n| format!("line {n}\n")).collect();
        let tail = output_tail(&output);
        assert!(tail.starts_with("line 11\n"));
        assert!(tail.ends_with("line 30"));
        assert_eq!(output_tail("  \n"), "");
    }

    #[test]
    fn tool_output_cap_watch_tail_bounds_a_two_megabyte_utf8_line() {
        let output = format!("{}END\n", "界".repeat(700_000));
        let tail = output_tail(&output);
        assert!(tail.len() <= WORKER_OUTPUT_TAIL_BYTES);
        assert!(tail.ends_with("END"));
        assert!(!tail.contains('\u{fffd}'));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tool_output_cap_watch_task_printing_two_megabyte_line() {
        let project = tempfile::tempdir().unwrap();
        let storage = tempfile::tempdir().unwrap();
        let ctx = context(project.path(), storage.path());
        let spawn: RawRequest = serde_json::from_value(json!({
            "id":"start-large-watch", "command":"bash", "session_id":SESSION,
            "worker_session":true,
            "params":{"command":"printf '%2097152s\\n' '' | tr ' ' x", "background":true,"timeout":30_000},
        })).unwrap();
        let launched = with_authenticated_principal(principal(project.path()), || {
            crate::commands::bash::handle(&spawn, &ctx)
        });
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap();
        let mut response =
            watch_with_wait_deadline(ctx.clone(), request(task, SESSION), Duration::from_secs(20))
                .await;
        assert_eq!(response.data["status"], "completed", "{response:?}");
        let original = response.data["output"].as_str().unwrap().to_owned();
        let output_path = response.data["output_path"].as_str().unwrap();
        let saved = std::fs::read_to_string(output_path).unwrap();
        assert_eq!(saved, format!("{}\n", "x".repeat(2 * 1024 * 1024)));
        assert!(original.contains(output_path), "{original}");
        assert!(original.len() <= 51_200);
        let mut text = original.clone();
        crate::response_finalize::finalize_tool_response(
            &mut response,
            &mut text,
            &ctx,
            SESSION,
            "bash_watch",
            false,
        );
        assert!(text.len() <= 51_200);
        assert_eq!(text, original, "the preview already fits the reply cap");
        assert_eq!(response.data["output"], original);
    }

    #[test]
    fn tool_output_cap_reuses_matching_task_capture() {
        let original = "capture line\n".repeat(10_000);
        let (dir, _) = terminal_watch_with_stdout(original.as_bytes());
        let ctx = context(dir.path(), dir.path());
        with_authenticated_principal(principal(dir.path()), || {
            let storage = crate::bash_background::task_storage_dir(&ctx);
            ctx.bash_background()
                .recover_watch_task(&storage, SESSION, TASK, Some(dir.path()), Some("runner"))
                .unwrap();
            let snapshot = ctx
                .bash_background()
                .observed_status(TASK, SESSION, 0)
                .unwrap();
            let path = snapshot.output_path.unwrap();
            let response = Response::success("id", json!({"output_path":path}));
            for tool in ["bash", "bash_watch", "bash_status"] {
                let mut text = original.clone();
                crate::tool_output::cap(&ctx, SESSION, tool, &response, &mut text);
                assert!(text.len() <= 51_200);
                assert!(text.ends_with(&format!(
                    "; full result saved to {path}; read it with read and a line range]"
                )));
                assert_eq!(std::fs::read_to_string(&path).unwrap(), original);
            }
            assert!(
                !crate::bash_background::task_storage_dir(&ctx)
                    .join("tool-results")
                    .exists(),
                "an identical task capture must not be copied"
            );
        });
    }
}

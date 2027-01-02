use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::sync::mpsc;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Map, Value};

use crate::alert_state::AcceptedDiagnosticSnapshot;
use crate::config::Config;
use crate::context::AppContext;
use crate::inspect::cache::ResolverConfigObservation;
use crate::inspect::diagnostics_category::{
    indexing_wait_reason, inspect_request_timeout, run_diagnostics_category, scope_walk_gap,
    scoped_coverage_all_files, scoped_coverage_candidates, start_inspect_rust_checks,
    InspectProducerWaitGap, InspectRustCheck, ScopeWalkBudget, OUTSIDE_PROJECT_REASON,
    OUTSIDE_PROJECT_REASON_CODE,
};
use crate::inspect::{
    format_wait_text, InspectCache, InspectCategory, InspectPhaseEntry, InspectPhaseId,
    InspectPhaseLog, InspectSnapshot, JobOutcome, JobScope,
};
use crate::lsp::client::RustCheckState;
use crate::lsp::manager::{
    ApplicabilityResolutionError, ApplicableServerFailure, ApplicableServerSnapshot,
    ApplicableServerStartOutcomes, NotApplicableServer, RustAnalyzerSession,
};
use crate::lsp::roots::ServerKey;
use crate::protocol::{RawRequest, Response};
use crate::response_finalize::{DispatchOutcome, PendingResponse};

#[cfg(test)]
mod test_counters {
    pub(super) use aft_engine::test_bridge::search_misc::lsp::document::CONTENT_HASH_READS;

    thread_local! {
        pub(super) static TIER2_CACHE_READS: std::cell::RefCell<Vec<super::InspectCategory>> = const {
            std::cell::RefCell::new(Vec::new())
        };
    }
}
const DEFAULT_TOP_K: usize = 20;
const MAX_TOP_K: usize = 100;
// The remaining reasons stay in the body and structured gaps. This is a
// presentation limit, not a limit on analysis or completion accounting.
const MAX_INSPECT_HEADER_PARTS: usize = 3;
// Early waits use at most half the remaining work time so a slow producer
// leaves room for other categories. Concurrent compiler checks and diagnostics
// collected last can use the remaining request work budget.
// The cap avoids turning large configured budgets into equally long waits.
const INSPECT_PHASE_WAIT_CAP: Duration = Duration::from_secs(60);
// Ordinary tool calls have a 25s client deadline (subc/health.rs). Cap every
// inspect, not only scoped requests, below it even with a long configured budget.
const INSPECT_REQUEST_CAP: Duration = Duration::from_secs(20);
/// Leave time to assemble and send the final response inside the request cap,
/// as well as headroom between the cap and the client's deadline.
const INSPECT_TERMINAL_MARGIN: Duration = Duration::from_secs(5);
// Final diagnostics must leave time to verify that the inspected files did not
// change, rather than making every slow producer also leave freshness unknown.
const INSPECT_STAT_VERIFICATION_MARGIN: Duration = Duration::from_secs(1);

mod deadline_payload;
use deadline_payload::{InspectTimeoutPayload, ScopeCompleteness, ScopeInventory};

struct ParsedScope {
    job: JobScope,
    roots: Vec<PathBuf>,
}

#[derive(Clone, Copy, Debug)]
struct InspectRequestDeadline {
    budget: Duration,
    terminal_at: Instant,
    work_at: Instant,
    #[cfg(test)]
    content_read_limit: Option<usize>,
    #[cfg(test)]
    checkpoint_worker: bool,
}

impl InspectRequestDeadline {
    fn for_request(req: &RawRequest, config: &Config) -> Self {
        Self::for_request_at(req, config, Instant::now())
    }

    fn for_request_at(_req: &RawRequest, config: &Config, started: Instant) -> Self {
        Self::new_at(
            inspect_request_timeout(config).min(INSPECT_REQUEST_CAP),
            INSPECT_TERMINAL_MARGIN,
            started,
        )
    }

    #[cfg(test)]
    fn new(budget: Duration, terminal_margin: Duration) -> Self {
        Self::new_at(budget, terminal_margin, Instant::now())
    }

    fn new_at(budget: Duration, terminal_margin: Duration, started: Instant) -> Self {
        let terminal_at = started + budget;
        let work_at = started + budget.saturating_sub(terminal_margin);
        Self {
            budget,
            terminal_at,
            work_at,
            #[cfg(test)]
            content_read_limit: None,
            #[cfg(test)]
            checkpoint_worker: false,
        }
    }

    fn work_at(self) -> Instant {
        self.work_at
    }

    fn diagnostics_deadline(self) -> Instant {
        self.diagnostics_deadline_at(Instant::now())
    }

    fn diagnostics_deadline_at(self, now: Instant) -> Instant {
        self.work_at
            - self
                .work_at
                .saturating_duration_since(now)
                .min(INSPECT_STAT_VERIFICATION_MARGIN)
    }

    fn phase_deadline(self, phase_limit: Duration) -> Instant {
        #[cfg(test)]
        if self.checkpoint_worker {
            return self.work_at;
        }
        let now = Instant::now();
        now + (self.work_at.saturating_duration_since(now) / 2).min(phase_limit)
    }

    fn has_work_budget(self) -> bool {
        #[cfg(test)]
        if self.content_read_limit.is_some_and(|limit| {
            test_counters::CONTENT_HASH_READS.with(|reads| reads.get() >= limit)
        }) {
            return false;
        }
        Instant::now() < self.work_at
    }

    fn timeout_detail(self, phase: InspectPhaseId) -> String {
        format!(
            "inspect_request_timeout: {} could not complete within the {}ms request budget ({}ms terminal reserve)",
            phase.as_str(),
            self.budget.as_millis(),
            self.terminal_at
                .saturating_duration_since(self.work_at)
                .as_millis(),
        )
    }
}

static DEFERRED_INSPECT_ROOTS: LazyLock<(Mutex<BTreeSet<PathBuf>>, Condvar)> =
    LazyLock::new(|| (Mutex::new(BTreeSet::new()), Condvar::new()));

#[cfg(any(test, feature = "test-support"))]
struct DeferredInspectBodyGate {
    request_id: Option<String>,
    arrival: DeferredInspectGateArrival,
    release: mpsc::Receiver<()>,
    short_circuit_to_stat: bool,
}

#[cfg(any(test, feature = "test-support"))]
enum DeferredInspectGateArrival {
    Started(mpsc::SyncSender<()>),
    #[cfg(test)]
    Checkpoint(tokio::sync::oneshot::Sender<()>),
}

#[cfg(any(test, feature = "test-support"))]
static DEFERRED_INSPECT_BODY_GATE: LazyLock<Mutex<Option<DeferredInspectBodyGate>>> =
    LazyLock::new(|| Mutex::new(None));
#[cfg(any(test, feature = "test-support"))]
static DEFERRED_INSPECT_TEST_LOCK: LazyLock<Mutex<()>> = LazyLock::new(|| Mutex::new(()));

#[cfg(any(test, feature = "test-support"))]
pub fn deferred_inspect_test_lock() -> std::sync::MutexGuard<'static, ()> {
    DEFERRED_INSPECT_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(any(test, feature = "test-support"))]
pub fn install_deferred_inspect_body_gate_for_test() -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
    install_deferred_inspect_body_gate(None, false)
}

#[cfg(any(test, feature = "test-support"))]
pub fn install_deferred_inspect_body_gate_for_request_for_test(
    request_id: &str,
) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
    install_deferred_inspect_body_gate(Some(request_id.to_string()), false)
}

#[cfg(any(test, feature = "test-support"))]
fn install_deferred_inspect_body_gate(
    request_id: Option<String>,
    short_circuit_to_stat: bool,
) -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
    let (started_tx, started_rx) = mpsc::sync_channel(1);
    let release_tx = arm_deferred_inspect_gate(
        request_id,
        short_circuit_to_stat,
        DeferredInspectGateArrival::Started(started_tx),
    );
    (started_rx, release_tx)
}

#[cfg(any(test, feature = "test-support"))]
fn arm_deferred_inspect_gate(
    request_id: Option<String>,
    short_circuit_to_stat: bool,
    arrival: DeferredInspectGateArrival,
) -> mpsc::SyncSender<()> {
    let (release_tx, release_rx) = mpsc::sync_channel(1);
    *DEFERRED_INSPECT_BODY_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(DeferredInspectBodyGate {
        request_id,
        arrival,
        release: release_rx,
        short_circuit_to_stat,
    });
    release_tx
}

#[cfg(any(test, feature = "test-support"))]
pub fn install_deferred_inspect_stat_gate_for_test() -> (mpsc::Receiver<()>, mpsc::SyncSender<()>) {
    install_deferred_inspect_body_gate(None, true)
}

#[cfg(any(test, feature = "test-support"))]
pub fn deferred_inspect_root_count_for_test(ctx: &AppContext) -> usize {
    // Unrelated inspect tests may hold permits for other roots in parallel.
    // Only this fixture's normalized root is evidence of its worker's lifetime.
    let config = ctx.config();
    let root = crate::path_identity::canonicalize_normalized(
        config
            .project_root
            .as_deref()
            .expect("fixture project root"),
    );
    usize::from(
        DEFERRED_INSPECT_ROOTS
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(&root),
    )
}

#[cfg(any(test, feature = "test-support"))]
fn wait_at_deferred_inspect_body_gate_for_test(
    deadline: InspectRequestDeadline,
    request_id: &str,
    require_named_gate: bool,
) -> bool {
    let mut slot = DEFERRED_INSPECT_BODY_GATE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let expected = slot.as_ref().and_then(|gate| gate.request_id.as_deref());
    if !expected.map_or(!require_named_gate, |expected| expected == request_id) {
        return false;
    }
    let gate = slot.take();
    drop(slot);
    let Some(gate) = gate else {
        return false;
    };
    match gate.arrival {
        DeferredInspectGateArrival::Started(started) => {
            let _ = started.send(());
        }
        #[cfg(test)]
        DeferredInspectGateArrival::Checkpoint(reached) => {
            let _ = reached.send(());
            // Hold the worker while the test advances the reply clock and checks the timeout response.
            let _ = gate.release.recv();
            return gate.short_circuit_to_stat;
        }
    }
    let hang_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if inspect_cancellation_requested()
            || Instant::now() >= hang_deadline
            || !deadline.has_work_budget()
        {
            return gate.short_circuit_to_stat;
        }
        match gate.release.recv_timeout(Duration::from_millis(5)) {
            Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {
                return gate.short_circuit_to_stat
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

#[cfg(not(any(test, feature = "test-support")))]
fn wait_at_deferred_inspect_body_gate_for_test(
    _deadline: InspectRequestDeadline,
    _request_id: &str,
    _require_named_gate: bool,
) -> bool {
    false
}

// Host abort tests need the call to remain in flight, regardless of project size.
// This environment-only seam also obeys the request budget and cancellation so
// an abort never has to wait for the artificial delay to expire.
fn delay_inspect_body_from_env_for_test(deadline: InspectRequestDeadline) {
    let Some(delay) = std::env::var("AFT_TEST_INSPECT_DELAY_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_millis)
    else {
        return;
    };
    wait_inspect_test_delay(
        delay,
        deadline,
        crate::executor::current_job_cancellation().as_ref(),
    );
}

fn wait_inspect_test_delay(
    delay: Duration,
    deadline: InspectRequestDeadline,
    cancellation: Option<&crate::executor::JobCancellation>,
) {
    let started = Instant::now();
    loop {
        let remaining = delay
            .saturating_sub(started.elapsed())
            .min(deadline.work_at().saturating_duration_since(Instant::now()));
        if remaining.is_zero() {
            return;
        }
        let wait = remaining.min(Duration::from_millis(50));
        if let Some(token) = cancellation {
            if token.wait_for_cancellation(wait) {
                return;
            }
        } else {
            std::thread::sleep(wait);
        }
    }
}

mod census;
#[cfg(test)]
use census::{
    capture_inspect_root_stats_until, capture_inspect_root_stats_while, INSPECT_STAT_CALLS,
};
use census::{
    verify_final_root_stats, DeferredInspectRootPermit, InspectRootStatSnapshot, InspectStatScope,
};

mod entry;
mod lsp_start;
mod reply;
pub use entry::{
    handle_inspect, handle_inspect_deferred, handle_inspect_deferred_with_reply_deadline,
};
use lsp_start::PreparedInspectLsp;

fn include_inspect_tests(req: &RawRequest) -> bool {
    req.params.get("includeTests").and_then(Value::as_bool) == Some(true)
}

/// Configure records which language servers apply to the project on a
/// background walk, and until it finishes the status bar reports project
/// diagnostics as pending. A blocking inspect answers only once its analysis is
/// current, so it waits for that walk, for at most half of its remaining work
/// time (capped at `INSPECT_PHASE_WAIT_CAP`), and the status bar it leaves
/// behind reads the walk's result instead of "pending".
///
/// Returns true when the walk was still running at the end of the wait. The
/// inspect then reports diagnostics as unknown with a named gap
/// (`applicability_walk_gap`), so its reply reads PARTIAL, and the status bar
/// says the walk is still running
/// (`diagnostics_reason: applicability_walk_running`).
fn wait_for_project_applicability_walk(ctx: &AppContext, deadline: InspectRequestDeadline) -> bool {
    if !ctx
        .config()
        .inspect
        .category_enabled(InspectCategory::Diagnostics)
    {
        return false;
    }
    let wait_until = deadline.phase_deadline(INSPECT_PHASE_WAIT_CAP);
    // Waits in short slices so a cancelled inspect stops waiting promptly.
    const SLICE: Duration = Duration::from_millis(100);
    loop {
        let remaining = wait_until.saturating_duration_since(Instant::now());
        if ctx.wait_for_project_applicability(remaining.min(SLICE)) {
            return false;
        }
        if inspect_cancellation_requested() {
            return true;
        }
        if remaining <= SLICE {
            crate::slog_warn!(
                "inspect: the language-server applicability walk is still running at the wait deadline; diagnostics reported as unknown"
            );
            return true;
        }
    }
}

/// The diagnostics gap an inspect reports when the project's language-server
/// applicability walk outlasted its wait: which servers apply is not yet
/// decided, so the diagnostics totals cannot be certified.
fn applicability_walk_gap() -> Value {
    serde_json::json!({
        "kind": "applicability_pending",
        "producer": "language-server applicability",
        "reason": "applicability_walk_running: the walk that decides which language servers apply to this project has not finished",
    })
}

/// Marks a diagnostics payload as not determined because the applicability
/// walk is still running, the same way a missing producer does: the aggregate
/// totals become unknown, the payload is incomplete, and the named gap says why.
/// Per-producer counts stay, since those producers did answer.
fn mark_applicability_walk_pending(payload: &mut Value) {
    if !payload.is_object() || payload["status"] == "not_requested" || payload["off"] == true {
        return;
    }
    for key in ["errors", "warnings", "info", "hints"] {
        payload[key] = Value::Null;
    }
    payload["complete"] = Value::Bool(false);
    if !payload["gaps"].is_array() {
        payload["gaps"] = serde_json::json!([]);
    }
    payload["gaps"]
        .as_array_mut()
        .expect("gaps was just made an array")
        .push(applicability_walk_gap());
}

/// Resolve the language servers an inspect should start, within the request
/// deadline. A scoped inspect considers only files inside the scope: a server
/// is selected only when at least one scoped file is one it handles, so a
/// scope of `.rs` files never starts TypeScript because some `.mjs` file lives
/// elsewhere in the project, and rust-analyzer starts only for the Cargo
/// workspace that owns the scoped Rust files.
///
/// The filesystem walk runs without the language-server manager lock; only
/// the per-server classification takes it. The walk covers the whole
/// inspected tree, and while it held the lock every other manager user
/// waited, including the standalone request loop, so a sibling `read` sent
/// during an inspect was not answered until the walk finished.
fn resolve_inspect_applicability(
    ctx: &AppContext,
    snapshot: &InspectSnapshot,
    scoped_roots: Option<&[PathBuf]>,
    deadline: Instant,
    include_tests: bool,
) -> Result<ApplicableServerSnapshot, ApplicabilityResolutionError> {
    let project_root = &snapshot.project_root;
    let config = &snapshot.config;
    if !config
        .inspect
        .category_enabled(InspectCategory::Diagnostics)
    {
        return Ok(ApplicableServerSnapshot::default());
    }
    let walk = crate::lsp::manager::walk_inspect_area(
        project_root,
        scoped_roots,
        config,
        deadline,
        include_tests,
        &snapshot.approved_project_folders,
    )?;
    let mut lsp = loop {
        if inspect_cancellation_requested() || Instant::now() >= deadline {
            return Err(ApplicabilityResolutionError::RequestDeadline {
                root: project_root.to_path_buf(),
            });
        }
        if let Some(lsp) = ctx.try_lsp() {
            break lsp;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut snapshot = lsp.classify_applicable_servers(walk, config);
    snapshot.prioritize_for_inspect();
    if scoped_roots.is_none() && !include_tests {
        lsp.store_project_applicability(snapshot.clone());
    }
    Ok(snapshot)
}

mod test_support;
pub use test_support::handle_inspect_warm_for_test;
#[cfg(any(test, feature = "test-support"))]
pub use test_support::handle_inspect_with_hang_budget_for_test;

pub fn handle_inspect_tool_call(req: &RawRequest, ctx: &AppContext) -> Response {
    let _read_deny = ctx.read_deny_guard();
    let _shares = ctx.network_share_guard(&req.id);
    let mut response = handle_inspect_tool_call_with_deadline(req, ctx, || {
        InspectRequestDeadline::for_request(req, &ctx.config())
    });
    crate::context::confinement::count_denied(&mut response);
    response
}

fn handle_inspect_tool_call_with_deadline(
    req: &RawRequest,
    ctx: &AppContext,
    make_deadline: impl FnOnce() -> InspectRequestDeadline,
) -> Response {
    if let Some(reason) = ctx.cache_unavailable_reason() {
        return Response::error(&req.id, crate::root_cache::CACHE_DIR_UNAVAILABLE, reason);
    }
    let _activity = ctx.lsp_diagnostics_activity();
    ctx.note_rust_analyzer_session(entry::request_rust_analyzer_session(req));
    let phase_log = InspectPhaseLog::for_request(req.id.clone());
    let deadline = make_deadline();
    let snapshot = match inspect_preflight(req, ctx, false) {
        Ok(snapshot) => snapshot,
        Err(response) => {
            if is_inspect_request_error(&response)
                || matches!(
                    response.data.get("code").and_then(Value::as_str),
                    Some("path_not_found" | "path_outside_root" | "root_too_broad")
                )
            {
                return response;
            }
            return root_resolution_failure(&req.id, &phase_log, &response);
        }
    };
    let scope = parse_scope(req, ctx, &snapshot.project_root)
        .expect("inspect preflight already validated the request scope");
    let scoped_roots = (!scope.roots.is_empty()).then_some(scope.roots.as_slice());
    let reports_diagnostics = scoped_roots.is_none() || diagnostics_selected(req);
    let applicability = if !reports_diagnostics {
        Ok(ApplicableServerSnapshot::default())
    } else {
        resolve_inspect_applicability(
            ctx,
            &snapshot,
            scoped_roots,
            deadline.work_at(),
            include_inspect_tests(req),
        )
    };
    let response = match applicability {
        Ok(applicability) => run_blocking_inspect_body(
            req,
            ctx,
            &snapshot,
            &scope,
            applicability,
            reports_diagnostics,
            !req.worker_session(),
            phase_log,
            deadline,
            None,
        ),
        Err(_) if inspect_cancellation_requested() => build_inspect_terminal(
            &req.id,
            &phase_log,
            InspectTerminal::Interrupted("cancelled while resolving diagnostics applicability"),
        ),
        Err(error) => build_inspect_terminal(
            &req.id,
            &phase_log,
            InspectTerminal::PhaseFailed {
                failed_phase: None,
                failure_reason: applicability_failure_reason(&error),
                failure_detail: Some(applicability_failure_detail(error)),
            },
        ),
    };
    let status = if response.success { "ok" } else { "error" };
    ctx.note_index_query(crate::logging::IndexPlane::Tier2, "inspect", 0, status);
    response
}

/// Diagnostics read the warm working set, with or without a request scope.
/// A blocking scoped request first has its started language servers analyze
/// the scoped files (see `scoped_diagnostics_sweep`); scope then filters the
/// rendered findings and adds per-file authority (named gaps for scoped files
/// no producer has authoritatively analyzed). `applicability_walk_pending`
/// marks the diagnostics result undetermined because the project's
/// language-server applicability walk is still running (see
/// `mark_applicability_walk_pending`).
fn handle_inspect_payload(
    req: &RawRequest,
    ctx: &AppContext,
    admitted_snapshot: Option<&InspectSnapshot>,
    force_root_diagnostics: bool,
    applicability_is_empty: bool,
    producer_failures: &[ApplicableServerFailure],
    not_applicable: &[NotApplicableServer],
    expected_producers: &[ServerKey],
    producer_wait_gaps: &[(ServerKey, InspectProducerWaitGap)],
    applicability_walk_pending: bool,
    phase_log: Option<&InspectPhaseLog>,
    request_deadline: Option<InspectRequestDeadline>,
    observed_stats: Option<&InspectRootStatSnapshot>,
    timeout_payload: Option<&InspectTimeoutPayload>,
    rust_checks: Vec<InspectRustCheck>,
    retained_diagnostics: Option<JobOutcome>,
) -> Response {
    let _inventory = observed_stats
        .and_then(|stats| stats.1.as_ref())
        .map(|inventory| inventory.install());
    let top_k = match parse_top_k(&req.params) {
        Ok(top_k) => top_k,
        Err(message) => return invalid_request(&req.id, message),
    };
    let offset = match parse_offset(&req.params) {
        Ok(offset) => offset,
        Err(message) => return invalid_request(&req.id, message),
    };
    let sections = match parse_sections(req.params.get("sections")) {
        Ok(sections) => sections,
        Err(message) => return invalid_request(&req.id, message),
    };

    let scope_was_provided = scope_was_provided(req.params.get("scope"));
    let owned_snapshot;
    let snapshot = match admitted_snapshot {
        Some(snapshot) => snapshot,
        None => {
            owned_snapshot = match build_snapshot(ctx) {
                Ok(mut snapshot) => {
                    if scope_was_provided {
                        snapshot.approved_project_folders = inspect_project_folders(req, ctx);
                    }
                    snapshot
                }
                Err(response) => return response.with_id(&req.id),
            };
            &owned_snapshot
        }
    };
    let parsed_scope = match parse_scope(req, ctx, &snapshot.project_root) {
        Ok(scope) => scope,
        Err(response) => return response,
    };
    let scope_was_provided = scope_was_provided && !parsed_scope.roots.is_empty();
    let scope_roots = scope_was_provided.then_some(parsed_scope.roots.as_slice());
    let scope = parsed_scope.job;
    let include_tests = include_inspect_tests(req);
    let scope_walk_deadline =
        request_deadline.map(|deadline| deadline.phase_deadline(INSPECT_PHASE_WAIT_CAP));
    let mut scope_candidates = scope_roots.map(|_| {
        scoped_coverage_candidates(
            &snapshot,
            &scope,
            &snapshot.config,
            scope_walk_deadline,
            include_tests,
        )
    });
    // File accounting describes the selected corpus, not a scanner's progress.
    // Blocking requests already captured this inventory for stat verification.
    let scoped_inventory: Option<ScopeInventory<'_>> = scope_roots.map(|roots| {
        let (mut files, in_root_complete) = scoped_in_root_files(
            &snapshot.project_root,
            roots,
            &scope,
            scope_walk_deadline,
            observed_stats,
        );
        // Count diagnostics candidates against the same census used for the
        // scope line, not a second walk that may find files the census missed.
        // Explicit external files count even if no language server handles them.
        if let Some(candidates) = &scope_candidates {
            for file in &candidates.files {
                if !files.contains(file)
                    && (!file.starts_with(&snapshot.project_root)
                        || (sections.requests_scoped_diagnostics()
                            && !crate::lsp::registry::servers_for_file(file, &snapshot.config)
                                .is_empty()))
                {
                    files.insert(file.clone());
                }
            }
        }
        let complete = in_root_complete
            && scope_candidates
                .as_ref()
                .is_none_or(|candidates| candidates.walk_complete);
        (roots, files.len() as u64, complete.into())
    });
    let mut empty_diagnostics_scope = false;
    if sections.requests_scoped_diagnostics()
        && (sections.detail_categories.is_empty() || sections.diagnostics_only())
        && scoped_inventory.is_some_and(|(_, count, completeness)| {
            completeness.is_complete() && (count == 0 || sections.diagnostics_only())
        })
        && scope_candidates
            .as_ref()
            .is_some_and(|candidates| candidates.files.is_empty() && candidates.walk_complete)
    {
        // The source census can include files without diagnostic producers. Only
        // enumerate those when no candidate can satisfy the requested checks.
        let all = scoped_coverage_all_files(
            &snapshot,
            &scope,
            &snapshot.config,
            scope_walk_deadline,
            include_tests,
        );
        empty_diagnostics_scope = all.files.is_empty() && all.walk_complete;
        scope_candidates = Some(all);
    }
    if let (Some(timeout), Some(inventory), Some(candidates)) =
        (timeout_payload, scoped_inventory, &scope_candidates)
    {
        timeout.publish_inventory(req, ctx, &snapshot, inventory, &candidates.files);
        #[cfg(test)]
        if let Some(deadline) = request_deadline {
            wait_at_deferred_inspect_body_gate_for_test(
                deadline,
                &format!("{}:inventory", req.id),
                true,
            );
        }
    }
    let diagnostics_requested = !scope_was_provided || sections.requests_scoped_diagnostics();

    if inspect_cancellation_requested() {
        return inspect_interrupted_response(
            &req.id,
            phase_log,
            "cancelled while collecting the scope inventory",
        );
    }

    let manager = ctx.inspect_manager();
    if let Some(checkout) = ctx.data_checkout() {
        manager.bind_data_checkout(&snapshot.project_root, &checkout);
    }
    let blocking_tier1_deadline = phase_log.map(|_| {
        request_deadline.map_or_else(
            || Instant::now() + inspect_request_timeout(snapshot.config.as_ref()),
            |deadline| deadline.phase_deadline(INSPECT_PHASE_WAIT_CAP),
        )
    });
    let mut outcomes = BTreeMap::new();
    let resolver_configs = ResolverConfigObservation::new(snapshot.project_root.clone());
    let mut rust_checks = Some(rust_checks);
    let mut retained_diagnostics = retained_diagnostics;
    for category in sections.reported_categories(scope_was_provided).copied() {
        if !snapshot.config.inspect.category_enabled(category) {
            outcomes.insert(category, JobOutcome::off());
        } else if let Some(outcome) = git_withheld_dead_code(ctx, category, &snapshot.config) {
            outcomes.insert(category, outcome);
        } else if scope_was_provided
            && !sections.detail_categories.is_empty()
            && !sections.includes(category)
            && !category.is_tier2()
        {
            // Keep the Tier-1 not_requested status without starting a producer.
            outcomes.insert(
                category,
                JobOutcome::Fresh {
                    payload: serde_json::json!({"status": "not_requested"}),
                },
            );
        }
    }
    if blocking_tier1_deadline.is_none() {
        // The nonblocking path gives each Tier-1 scan a short soft deadline. Join
        // those completion events before queuing parse-heavy Tier-2 work so the
        // request cannot consume its own budget waiting behind work it enqueued.
        for category in [InspectCategory::Metrics, InspectCategory::Todos] {
            if outcomes.contains_key(&category) {
                continue;
            }
            if inspect_cancellation_requested() {
                return inspect_interrupted_response(
                    &req.id,
                    phase_log,
                    "cancelled while scheduling initial category scans",
                );
            }
            let outcome = manager.submit_category_with_callgraph(
                snapshot.clone(),
                category,
                scope.clone(),
                None,
            );
            outcomes.insert(category, outcome);
        }
    }
    let mut tier2_receivers = BTreeMap::new();
    for category in InspectCategory::active()
        .iter()
        .copied()
        .filter(|category| category.is_tier2())
    {
        if outcomes.contains_key(&category) {
            continue;
        }
        if scope_was_provided || !ctx.inspect_writer() {
            continue;
        }
        if request_deadline.is_some_and(|deadline| !deadline.has_work_budget()) {
            outcomes.insert(
                category,
                JobOutcome::Failed {
                    message: request_deadline
                        .expect("checked request deadline")
                        .timeout_detail(InspectPhaseId::Tier2Rescan),
                },
            );
            continue;
        }
        let manager = manager.clone();
        let snapshot = snapshot.clone();
        let scope = scope.clone();
        let callgraph_phase = phase_log.and_then(|phase_log| {
            if category != InspectCategory::DeadCode {
                return None;
            }
            // Shared with dead_code projection (stale backend rows are not
            // ready). Completion is owned by finish_tier2_phases from the
            // builder aggregate so this check cannot mark callgraph_ready
            // while the builder still reports callgraph_unavailable.
            if !manager.callgraph_ready_for_snapshot(&snapshot) {
                crate::slog_debug!("tier2 dead_code: callgraph store not ready at inspect start");
            }
            Some(phase_log.start(InspectPhaseEntry::category(
                InspectPhaseId::CallgraphReady,
                category,
            )))
        });
        let tier2_phase = phase_log.map(|phase_log| {
            phase_log.start(InspectPhaseEntry::category(
                InspectPhaseId::Tier2Rescan,
                category,
            ))
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let cancellation = crate::executor::current_job_cancellation();
        let io_budget = crate::bounded_io::current();
        let judged = crate::context::confinement::judged_call();
        let grant_scope = crate::access_policy::current_scope();
        let ask_route = crate::access_policy::capture_ask_route();
        let inventory = crate::inspect::inventory::current(&snapshot.project_root);
        std::thread::spawn(move || {
            let _io = crate::bounded_io::enter(io_budget);
            let _judged = crate::context::confinement::carry_judged_call(judged);
            let _inventory = inventory.as_ref().map(|inventory| inventory.install());
            let _ask_route = ask_route.install();
            let _grant_scope = crate::access_policy::scope_guard(grant_scope);
            let _cancellation = cancellation.map(crate::executor::install_job_cancellation);
            let outcome = if force_root_diagnostics {
                manager.tier2_run_with_reuse_blocking_fresh(snapshot, category, scope)
            } else {
                manager.tier2_run_with_reuse_blocking(snapshot, category, scope)
            };
            let _ = tx.send(outcome);
        });
        tier2_receivers.insert(
            category,
            (
                rx,
                request_deadline.map_or_else(
                    || std::time::Instant::now() + INSPECT_PHASE_WAIT_CAP,
                    |deadline| deadline.phase_deadline(INSPECT_PHASE_WAIT_CAP),
                ),
                callgraph_phase,
                tier2_phase,
            ),
        );
    }

    // Diagnostics goes last: a blocking scoped request spends part of the
    // budget asking language servers to analyze the scoped files, and the
    // other categories' scans must not find their shared deadline already
    // used up by that wait. Once they finish, diagnostics can use what remains.
    let ordered_categories = sections
        .reported_categories(scope_was_provided)
        .filter(|category| **category != InspectCategory::Diagnostics)
        .chain(
            sections
                .reported_categories(scope_was_provided)
                .filter(|category| **category == InspectCategory::Diagnostics),
        );
    for category in ordered_categories {
        if outcomes.contains_key(category) {
            continue;
        }
        if inspect_cancellation_requested() {
            return inspect_interrupted_response(
                &req.id,
                phase_log,
                "cancelled while collecting category results",
            );
        }
        let outcome = if *category == InspectCategory::Diagnostics && !diagnostics_requested {
            JobOutcome::Fresh {
                payload: serde_json::json!({"status": "not_requested"}),
            }
        } else if *category == InspectCategory::Diagnostics {
            // Read the warm LSP store with named gaps for producers whose wait
            // expired. A blocking scoped request first has its started servers
            // analyze the scoped files within the remaining request budget.
            #[cfg(any(test, feature = "test-support"))]
            if let Some(deadline) = request_deadline {
                wait_at_deferred_inspect_body_gate_for_test(
                    deadline,
                    &format!("{}:diagnostics", req.id),
                    true,
                );
            }
            retained_diagnostics.take().unwrap_or_else(|| {
                run_diagnostics_category(
                    ctx,
                    &snapshot,
                    &scope,
                    scope_was_provided,
                    scope_candidates.as_ref(),
                    applicability_is_empty,
                    producer_failures,
                    not_applicable,
                    expected_producers,
                    producer_wait_gaps,
                    request_deadline.map(InspectRequestDeadline::diagnostics_deadline),
                    rust_checks.take().unwrap_or_default(),
                    include_tests,
                )
            })
        } else if category.is_tier2() {
            if let Some((rx, deadline, callgraph_phase, tier2_phase)) =
                tier2_receivers.remove(category)
            {
                match receive_tier2_completion_until(
                    rx,
                    manager.as_ref(),
                    *category,
                    deadline,
                    request_deadline,
                ) {
                    Some(outcome) => {
                        finish_tier2_phases(&outcome, callgraph_phase, tier2_phase);
                        outcome
                    }
                    None => {
                        return inspect_interrupted_response(
                            &req.id,
                            phase_log,
                            "cancelled while waiting for a Tier-2 result",
                        )
                    }
                }
            } else {
                // A read-only daemon may serve a cached aggregate only when the
                // stat-verification path proves that artifact is still current.
                #[cfg(test)]
                test_counters::TIER2_CACHE_READS.with_borrow_mut(|reads| reads.push(*category));
                manager.tier2_read_cached_readonly_with_resolver_configs(
                    snapshot.clone(),
                    *category,
                    scope.clone(),
                    &resolver_configs,
                )
            }
        } else if let Some(deadline) = blocking_tier1_deadline {
            manager.submit_category_until(snapshot.clone(), *category, scope.clone(), deadline)
        } else {
            manager.submit_category_with_callgraph(snapshot.clone(), *category, scope.clone(), None)
        };
        outcomes.insert(*category, outcome);
    }
    if applicability_walk_pending {
        if let Some(JobOutcome::Fresh { payload }) = outcomes.get_mut(&InspectCategory::Diagnostics)
        {
            mark_applicability_walk_pending(payload);
        }
    }

    if empty_diagnostics_scope {
        if let Some(JobOutcome::Fresh { payload }) = outcomes.get_mut(&InspectCategory::Diagnostics)
        {
            payload["complete"] = Value::Bool(false);
            let gaps = payload
                .as_object_mut()
                .expect("diagnostics payload")
                .entry("gaps")
                .or_insert_with(|| Value::Array(Vec::new()))
                .as_array_mut()
                .expect("diagnostics gaps");
            gaps.push(
                serde_json::json!({"kind": "empty_scope", "reason": "no files in this scope"}),
            );
        }
    }

    attach_project_language_coverage(&mut outcomes, &snapshot, &scope, observed_stats);
    // Dead code and unused exports read the dead-code graph, which this
    // request built or reused. It is released once no request has read it
    // for a while.
    if [InspectCategory::DeadCode, InspectCategory::UnusedExports]
        .iter()
        .any(|category| {
            snapshot.config.inspect.category_enabled(*category) && outcomes.contains_key(category)
        })
    {
        manager.note_dead_code_request(Instant::now());
    }
    // Truthful fleet-status values update from whatever this collection proved,
    // even when the freshness gate below refuses the payload: a verified count
    // stays verified, and pending or failed categories remain absent rather
    // than reading as zero.
    if !scope_was_provided {
        refresh_status_bar_counts(ctx, &outcomes);
    }

    // Preserve the distinction between a skipped project check and a cached
    // result that has its own gaps. A skipped check is a gap only if requested.
    if scope_was_provided {
        for (category, outcome) in &mut outcomes {
            if category.is_tier2() && !matches!(outcome, JobOutcome::Fresh { .. }) {
                let reason = match &*outcome {
                    JobOutcome::Failed { message } => message.clone(),
                    JobOutcome::Stale { .. } => "cached analysis freshness could not be verified".into(),
                    _ if ctx.is_worktree_bridge() => "analysis not available in this worktree; scoped inspection does not run Tier-2".into(),
                    _ => "analysis not ready; scoped inspection does not wait for Tier-2".into(),
                };
                let mut payload = manager.tier2_incomplete_payload(
                    &snapshot,
                    *category,
                    &scope,
                    "tier2_unavailable",
                    reason,
                );
                payload["not_computed"] = Value::Bool(true);
                *outcome = JobOutcome::Fresh { payload };
            }
        }
    }
    if request_deadline.is_some() {
        // Completed categories survive another scanner's budget exhaustion. Do
        // not reuse unverified stale rows as if they were current findings.
        for (category, outcome) in outcomes.iter_mut() {
            if !matches!(outcome, JobOutcome::Fresh { .. }) {
                let reason = match &*outcome {
                    JobOutcome::Failed { message } => message.clone(),
                    _ => "analysis did not finish within its wait budget".to_string(),
                };
                // Name the scanner that did not finish; the gap has no
                // language server behind it.
                let producer = if category.is_tier2() {
                    format!("{} analysis (Tier-2)", category.as_str())
                } else {
                    format!("{} scanner", category.as_str())
                };
                let payload = if category.is_tier2() {
                    manager.tier2_incomplete_payload(
                        &snapshot,
                        *category,
                        &scope,
                        "analysis_incomplete",
                        reason,
                    )
                } else {
                    serde_json::json!({
                        "unavailable": true, "complete": false,
                         "gaps": [{"kind": "analysis_incomplete", "producer": producer, "reason": format!("{reason}{}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", "")) }]
                    })
                };
                *outcome = JobOutcome::Fresh { payload };
            }
        }
    }
    let payloads = match fresh_payloads(&outcomes, sections.reported_categories(scope_was_provided))
    {
        Ok(payloads) => payloads,
        Err(message) => return Response::error(&req.id, "inspect_not_fresh", message),
    };

    let mut payload = build_inspect_payload_with_offset(
        &snapshot,
        &payloads,
        &sections,
        top_k,
        offset,
        ctx,
        scoped_inventory,
        None,
    );
    // A scoped answer carries only the notes of servers for its own files; a
    // TypeScript SDK note from a server started for another request does not
    // belong in an answer about Rust files.
    let runtime_notes = if scope_was_provided {
        scoped_runtime_notes(ctx, || {
            scope_producer_keys(
                &snapshot,
                &scope,
                expected_producers,
                producer_failures,
                include_tests,
            )
        })
    } else {
        ctx.lsp().runtime_notes()
    };
    entry::append_inspect_notes(&mut payload, ctx, &runtime_notes);
    Response::success(&req.id, payload)
}

fn attach_project_language_coverage(
    outcomes: &mut BTreeMap<InspectCategory, JobOutcome>,
    snapshot: &InspectSnapshot,
    scope: &JobScope,
    observed_stats: Option<&InspectRootStatSnapshot>,
) {
    use crate::inspect::job::{
        attach_dead_code_language_coverage, is_non_js_ts_project_analysis_file,
    };

    let has_result = |category| {
        matches!(outcomes.get(&category), Some(JobOutcome::Fresh { payload })
            if payload["status"] != "pending" && payload["off"] != true)
    };
    let dead_code = has_result(InspectCategory::DeadCode);
    let js_ts_checks = [InspectCategory::Cycles, InspectCategory::UnusedExports];
    if !dead_code && !js_ts_checks.into_iter().any(has_result) {
        return;
    }
    // Use the scanner's source census, not manifests or files visited only by
    // the diagnostics walk. The graph results themselves are filtered to scope.
    let files = if let Some(stats) = observed_stats {
        stats
            .0
            .iter()
            .map(|(path, _)| path.clone())
            .filter(|path| scope.contains(path))
            .collect::<Vec<_>>()
    } else {
        crate::callgraph::walk_project_files(
            &snapshot.project_root,
            if crate::data_layer::read_fence::active() {
                crate::project_walk::IgnoreFileAccess::Fenced
            } else {
                crate::project_walk::IgnoreFileAccess::Allowed
            },
        )
        .filter(|file| scope.contains(file))
        .collect()
    };
    if dead_code {
        if let Some(JobOutcome::Fresh { payload }) = outcomes.get_mut(&InspectCategory::DeadCode) {
            attach_dead_code_language_coverage(payload, &files);
        }
    }
    if files
        .iter()
        .any(|file| is_non_js_ts_project_analysis_file(file))
    {
        for category in js_ts_checks {
            if let Some(JobOutcome::Fresh { payload }) = outcomes.get_mut(&category) {
                payload["includes_other_source_languages"] = Value::Bool(true);
            }
        }
    }
}

fn scoped_in_root_files(
    project_root: &Path,
    scope_roots: &[PathBuf],
    scope: &JobScope,
    deadline: Option<Instant>,
    observed_stats: Option<&InspectRootStatSnapshot>,
) -> (BTreeSet<PathBuf>, bool) {
    observed_stats
        .filter(|stats| stats.1.is_some())
        .map_or_else(
            || {
                let budget = ScopeWalkBudget::new(deadline);
                let walk_budget = budget.clone();
                let files = crate::callgraph::walk_project_files_in_scope_while(
                    project_root,
                    if crate::data_layer::read_fence::active() {
                        crate::project_walk::IgnoreFileAccess::Fenced
                    } else {
                        crate::project_walk::IgnoreFileAccess::Allowed
                    },
                    scope_roots,
                    move || walk_budget.keep_walking(),
                )
                .filter(|file| !scope.denies(file))
                .collect();
                (files, budget.complete())
            },
            |stats| {
                let files = stats
                    .0
                    .iter()
                    .filter(|(file, _)| scope.contains(file))
                    .map(|(file, _)| file.clone())
                    .collect();
                (files, true)
            },
        )
}

fn scoped_runtime_notes(
    ctx: &AppContext,
    producer_keys: impl FnOnce() -> std::collections::HashSet<ServerKey>,
) -> Vec<String> {
    // Scope discovery can walk the project and its tsconfigs. Only inspect the
    // client roster while locked, then release the guard before that discovery.
    let has_notes = ctx.lsp().has_runtime_notes();
    if !has_notes {
        return Vec::new();
    }
    let producer_keys = producer_keys();
    ctx.lsp().runtime_notes_for(&producer_keys)
}

fn append_inspect_runtime_notes(payload: &mut Value, runtime_notes: &[String]) {
    if !runtime_notes.is_empty() {
        let actionable = runtime_notes
            .iter()
            .filter(|note| {
                note.starts_with("TypeScript ")
                    && note.contains("AFT cache fallback; not the project's pinned TypeScript")
            })
            .cloned()
            .collect::<Vec<_>>();
        let rendered_notes = collapse_runtime_notes(&actionable);
        if let Some(text) = payload
            .get_mut("text")
            .filter(|_| !rendered_notes.is_empty())
        {
            if let Some(existing) = text.as_str() {
                *text = Value::String(text_gaps::before_gaps(existing, &rendered_notes.join("\n")));
            }
        }
        payload["lsp_runtime_notes"] = serde_json::json!(runtime_notes);
    }
}

/// Collapse runtime notes that differ only in their trailing parenthesized
/// path, such as one "TypeScript 5.9.3: project installation (<tsserver>)"
/// per TypeScript server, into one line with a count and the first path.
/// Distinct notes keep their first-seen order. A single known project SDK is
/// routine; keep SDK notes when selection is uncertain, falls back, or names
/// multiple installations (even when those installations have the same version).
fn collapse_runtime_notes(notes: &[String]) -> Vec<String> {
    let typescript_notes = notes
        .iter()
        .filter(|note| note.starts_with("TypeScript ") || note.starts_with("TypeScript:"))
        .collect::<std::collections::HashSet<_>>();
    let routine_sdk = if typescript_notes.len() == 1 {
        typescript_notes.iter().next().copied().filter(|note| {
            note.strip_prefix("TypeScript ")
                .and_then(|note| note.split_once(": "))
                .is_some_and(|(version, source)| {
                    version != "unknown"
                        && (source.starts_with("project installation (")
                            || source
                                .starts_with("native language server (project installation) ("))
                })
        })
    } else {
        None
    };
    let mut groups: Vec<(&str, Vec<&str>)> = Vec::new();
    for note in notes {
        if Some(note) == routine_sdk {
            continue;
        }
        let (head, detail) = match note
            .strip_suffix(')')
            .and_then(|rest| rest.rsplit_once(" ("))
        {
            Some((head, detail)) => (head, detail),
            None => (note.as_str(), ""),
        };
        match groups.iter_mut().find(|(known, _)| *known == head) {
            Some((_, details)) => {
                if !details.contains(&detail) {
                    details.push(detail);
                }
            }
            None => groups.push((head, vec![detail])),
        }
    }
    groups
        .into_iter()
        .map(|(head, details)| match details.as_slice() {
            [""] => head.to_string(),
            [detail] => format!("{head} ({detail})"),
            [first, ..] => format!("{head} ×{} (first: {first})", details.len()),
            [] => head.to_string(),
        })
        .collect()
}

/// The language servers a scoped inspect answers for. A blocking request
/// already resolved them from the scoped files (started or failed); the
/// nonblocking path derives them from the scoped files directly.
fn scope_producer_keys(
    snapshot: &InspectSnapshot,
    scope: &JobScope,
    expected_producers: &[ServerKey],
    producer_failures: &[ApplicableServerFailure],
    include_tests: bool,
) -> std::collections::HashSet<ServerKey> {
    if expected_producers.is_empty() && producer_failures.is_empty() {
        return crate::inspect::diagnostics_category::scope_producer_keys(
            snapshot,
            scope,
            include_tests,
        );
    }
    expected_producers
        .iter()
        .cloned()
        .chain(
            producer_failures
                .iter()
                .map(|failure| failure.server_key.clone()),
        )
        .collect()
}

pub(crate) fn handle_inspect_deferred_with_clock(
    req: &RawRequest,
    ctx: Arc<AppContext>,
    force_restrict: bool,
    reply_deadline: Option<Instant>,
    rust_analyzer_session: Option<RustAnalyzerSession>,
    now: impl Fn() -> Instant + Send + 'static,
) -> DispatchOutcome {
    let _read_deny = ctx.read_deny_guard();
    let _shares = ctx.network_share_guard(&req.id);
    let read_deny = crate::context::confinement::read_deny::current();
    let generation = ctx.configure_generation();
    let watcher_gap = crate::response_finalize::watcher_query_gap(&ctx, "inspect");
    let request_id = req.id.clone();
    let phase_log = InspectPhaseLog::for_request(request_id.clone());
    let mut deadline = InspectRequestDeadline::for_request_at(req, &ctx.config(), now());
    if let Some(reply_deadline) = reply_deadline {
        deadline.terminal_at = deadline.terminal_at.min(reply_deadline);
        deadline.budget = deadline.terminal_at.saturating_duration_since(now());
        deadline.work_at = deadline
            .work_at
            .min(deadline.terminal_at - INSPECT_TERMINAL_MARGIN.min(deadline.budget / 2));
    }
    let snapshot = match inspect_preflight(req, &ctx, force_restrict) {
        Ok(snapshot) => snapshot,
        // Only an answer given here can still be put to the person as a
        // permission question: a deferred one is sent as it is, and a main
        // agent would read about a permission that nobody was asked for.
        Err(response)
            if crate::access_policy::linked_worktree::head_session().is_some()
                && crate::access_policy::is_access_request(&response) =>
        {
            return DispatchOutcome::Immediate(response);
        }
        Err(response) if is_inspect_request_error(&response) => {
            return deferred_response(request_id, response);
        }
        Err(response) => {
            return deferred_response(
                request_id,
                root_resolution_failure(&req.id, &phase_log, &response),
            );
        }
    };
    let scope = parse_scope(req, &ctx, &snapshot.project_root)
        .expect("inspect preflight already validated the request scope");
    let scoped_roots = (!scope.roots.is_empty()).then_some(scope.roots.as_slice());
    let reports_diagnostics = scoped_roots.is_none() || diagnostics_selected(req);
    // Prepare a fallback without findings counts before producer or graph waits:
    // unfinished analysis must not look like zero findings. Deadline polling
    // must never need the locks held by slow analysis.
    let timeout_payload = Arc::new(InspectTimeoutPayload::new(req, &ctx, &snapshot, &scope));
    let worker_timeout_payload = Arc::clone(&timeout_payload);
    let timeout_log = phase_log.clone();
    let timeout_id = request_id.clone();
    let sections = parse_sections(req.params.get("sections"))
        .expect("inspect sections were validated during preflight");
    let request = RawRequest {
        id: req.id.clone(),
        command: req.command.clone(),
        lsp_hints: req.lsp_hints.clone(),
        session_id: req.session_id.clone(),
        params: req.params.clone(),
    };
    // Start any on-demand call-graph build here, while this request still runs
    // under its root actor. The body below runs on a detached thread without
    // one, where starting the build would leave it to a later query instead.
    let completion_request_id = request_id.clone();
    let shutdown_log = phase_log.clone();
    let cancellation = crate::executor::current_job_cancellation()
        .unwrap_or_else(crate::executor::JobCancellation::new);
    let worker_cancellation = cancellation.clone();
    let timeout_cancellation = cancellation.clone();
    let root = snapshot.project_root.clone();
    let (tx, rx) = crate::response_finalize::pending_response_channel();
    // The request's admitted config, installed on the worker below.
    let admitted_config = ctx.config();
    let grant_scope = crate::access_policy::current_scope();
    let ask_route = crate::access_policy::capture_ask_route();
    let io_budget = Some(
        crate::bounded_io::current()
            .unwrap_or_else(|| crate::bounded_io::Budget::after(deadline.budget))
            .capped(deadline.terminal_at),
    );
    let judged = crate::context::confinement::judged_call();
    let server_caller = crate::lsp::server_start::current();
    let reply_names = crate::host_tool_names::ReplyToolNames::current();
    let reply_availability = crate::tool_gate::ReplyToolAvailability::current();
    let timeout_availability = reply_availability.clone();
    std::thread::Builder::new()
        .name("aft-inspect-request".into())
        .spawn(move || {
            let _names = reply_names.enter();
            let _availability = reply_availability.as_ref().map(|tools| tools.enter());
            #[cfg(test)]
            let (deadline, io_budget) =
                deferred_terminal_tests::checkpoint_worker_budget(&request.id, deadline, io_budget);
            let _io = crate::bounded_io::enter(io_budget);
            let _read_deny = crate::context::confinement::carry_read_deny(read_deny);
            let _judged = crate::context::confinement::carry_judged_call(judged);
            let _server_caller = crate::lsp::server_start::enter(server_caller);
            let _ask_route = ask_route.install();
            let _grant_scope = crate::access_policy::scope_guard(grant_scope);
            let _config_pin = ctx.pin_config_to(admitted_config);
            let _cancellation = crate::executor::install_job_cancellation(worker_cancellation);
            let _force_restrict = force_restrict.then(|| ctx.force_restrict_guard(&request.id));
            let _activity = ctx.lsp_diagnostics_activity();
            // A policy transition can wait for the LSP manager.
            // Keep it inside the deferred request's independently bounded body.
            if let Some(session) = rust_analyzer_session {
                ctx.note_rust_analyzer_session(session);
            }
            // Discovery can wait for the manager or walk a large scope. Run it
            // outside executor setup so a slow manager cannot prevent another
            // session from configuring the same project.
            let applicability = if !reports_diagnostics {
                Ok(ApplicableServerSnapshot::default())
            } else {
                resolve_inspect_applicability(
                    &ctx,
                    &snapshot,
                    (!scope.roots.is_empty()).then_some(scope.roots.as_slice()),
                    deadline.work_at(),
                    include_inspect_tests(&request),
                )
            };
            let applicability = match applicability {
                Ok(applicability) => applicability,
                Err(error) => {
                    let terminal = if inspect_cancellation_requested() {
                        InspectTerminal::Interrupted(
                            "cancelled while resolving diagnostics applicability",
                        )
                    } else {
                        InspectTerminal::PhaseFailed {
                            failed_phase: None,
                            failure_reason: applicability_failure_reason(&error),
                            failure_detail: Some(applicability_failure_detail(error)),
                        }
                    };
                    let _ = tx.send(build_inspect_terminal(&request.id, &phase_log, terminal));
                    return;
                }
            };

            // Queueing instead of sharing a response keeps request-specific scopes,
            // phase logs, and terminals independent while bounding expensive work to
            // one detached inspect body per root.
            let mut response = match DeferredInspectRootPermit::acquire(root, deadline) {
                Some(_permit) => run_blocking_inspect_body(
                    &request,
                    &ctx,
                    &snapshot,
                    &scope,
                    applicability,
                    reports_diagnostics,
                    rust_analyzer_session == Some(RustAnalyzerSession::Head),
                    phase_log,
                    deadline,
                    Some(&worker_timeout_payload),
                ),
                None if inspect_cancellation_requested() => build_inspect_terminal(
                    &request.id,
                    &phase_log,
                    InspectTerminal::Interrupted("cancelled while waiting for the inspect permit"),
                ),
                None => build_inspect_terminal(
                    &request.id,
                    &phase_log,
                    request_deadline_terminal(next_phase(&applicability), deadline),
                ),
            };
            crate::response_finalize::finish_watcher_query(
                &ctx,
                generation,
                &mut response,
                watcher_gap,
            );
            if response.success {
                if let Some(payload) = response.data.as_object_mut() {
                    let sections = parse_sections(request.params.get("sections"))
                        .expect("inspect sections were validated during preflight");
                    set_inspect_completion(payload, &sections);
                }
            }
            crate::context::confinement::count_denied(&mut response);
            let _ = tx.send(crate::bounded_io::finish_response(response));
        })
        .expect("spawn inspect request worker");
    let mut settled = false;
    DispatchOutcome::Deferred(
        PendingResponse::from_receiver(
            completion_request_id,
            String::new(),
            String::new(),
            rx,
            move |_, completion| {
                if settled {
                    return None;
                }
                match completion {
                    Ok(response) if inspect_failure_reason(&response) != "inspect_request_timeout" => {
                        settled = true;
                        Some(response)
                    }
                    _ if timeout_cancellation.cancel_requested_before_commit() => {
                        settled = true;
                        Some(build_inspect_terminal(&timeout_id, &timeout_log, InspectTerminal::Interrupted("cancelled while the reply was pending")))
                    }
                    Err(std::sync::mpsc::TryRecvError::Empty) if now() < deadline.work_at() => None,
                    _ => {
                        settled = true;
                        timeout_cancellation.request_cancel();
                        let _names = reply_names.enter();
                        let _availability = timeout_availability.as_ref().map(|tools| tools.enter());
                        Some(build_inspect_terminal(&timeout_id, &timeout_log,
                            InspectTerminal::Fresh(timeout_payload.get(), sections.clone())))
                    }
                }
            },
        )
        // A completion-only wake cannot enforce an overall deadline when the
        // producer never sends. Keep the transport timer armed independently.
        .with_poll_interval(Duration::from_millis(50))
        .with_cancellation(cancellation)
        .with_shutdown(inspect_shutdown_terminal(request_id, shutdown_log)),
    )
}

fn inspect_preflight(
    req: &RawRequest,
    ctx: &AppContext,
    force_restrict: bool,
) -> Result<InspectSnapshot, Response> {
    parse_top_k(&req.params).map_err(|message| invalid_request(&req.id, message))?;
    parse_offset(&req.params).map_err(|message| invalid_request(&req.id, message))?;
    parse_sections(req.params.get("sections"))
        .map_err(|message| invalid_request(&req.id, message))?;
    let mut snapshot = build_snapshot(ctx).map_err(|response| response.with_id(&req.id))?;
    let scope = parse_scope(req, ctx, &snapshot.project_root)?;
    if !force_restrict && !scope.roots.is_empty() {
        snapshot.approved_project_folders = inspect_project_folders(req, ctx);
    }
    Ok(snapshot)
}

fn inspect_project_folders(req: &RawRequest, ctx: &AppContext) -> Vec<PathBuf> {
    if ctx.request_force_restrict(&req.id) {
        Vec::new()
    } else {
        ctx.approved_project_folders(req.session())
    }
}

// Argument errors need a corrected request, not an analysis retry. Hosts also
// need the original access request to prompt for consent.
fn is_inspect_request_error(response: &Response) -> bool {
    response.data["code"] == "invalid_request" || crate::access_policy::is_access_request(response)
}

fn root_resolution_failure(id: &str, phase_log: &InspectPhaseLog, response: &Response) -> Response {
    build_inspect_terminal(
        id,
        phase_log,
        InspectTerminal::PhaseFailed {
            failed_phase: None,
            failure_reason: "root_resolution_failed",
            failure_detail: response.data["message"].as_str().map(str::to_owned),
        },
    )
}

fn deferred_response(request_id: String, response: Response) -> DispatchOutcome {
    let response = crate::access_policy::finish_current_plugin_response(response);
    let (tx, rx) = crate::response_finalize::pending_response_channel();
    let _ = tx.send(response);
    DispatchOutcome::Deferred(PendingResponse::from_receiver(
        request_id,
        String::new(),
        String::new(),
        rx,
        |_, completion| completion.ok(),
    ))
}

fn inspect_shutdown_terminal(
    request_id: String,
    phase_log: InspectPhaseLog,
) -> crate::response_finalize::PendingResponseShutdown {
    Box::new(move |_| {
        build_inspect_terminal(
            &request_id,
            &phase_log,
            InspectTerminal::PhaseFailed {
                failed_phase: phase_log.in_flight_entry(),
                failure_reason: "daemon_shutdown",
                failure_detail: None,
            },
        )
    })
}

/// Feed the status bar's TODO count from inspect outcomes. Only a verified
/// payload supplies the count; a pending or failed TODO scan leaves the last
/// known value in place instead of replacing it with zero.
fn refresh_status_bar_counts(ctx: &AppContext, outcomes: &BTreeMap<InspectCategory, JobOutcome>) {
    // `JobOutcome::payload()` exposes only Fresh data or a stat-verified stale
    // cache, so an unavailable category cannot overwrite a proven value.
    let todos = outcomes
        .get(&InspectCategory::Todos)
        .and_then(JobOutcome::payload)
        .and_then(|payload| available_count_from_payload(InspectCategory::Todos, payload));
    ctx.update_status_bar_todos(todos);
}

/// `reports_diagnostics` is false only for a scoped inspect that did not
/// select diagnostics; every other inspect first waits for the background
/// applicability walk (see `wait_for_project_applicability_walk`).
/// How long an inspect waits, once the watcher has acknowledged its flush
/// marker, for the changes the watcher saw before the marker to be handed to
/// the index store. The watcher holds a changed path for its 250 ms flush
/// window before passing it on, and the dispatch thread then records it in
/// the store, so this leaves room for both.
const WATCHER_CATCH_UP_LIMIT: Duration = Duration::from_secs(1);

/// Makes the index store hold every change made on disk before this inspect
/// started, before the TODO count and dead code read the store's records.
///
/// The store hears of a change made outside AFT only through the file
/// watcher, and native file events can arrive after the request does
/// (FSEvents and Windows notifications are slower than inotify). So the
/// watcher is asked to acknowledge a flush marker, which it sees only after
/// every earlier event, and the inspect then waits until those events have
/// been recorded in the store. When that cannot be confirmed (no watcher
/// runs, the marker is not acknowledged in time, or the hand-over does not
/// finish in time), the store compares its files with the disk instead, as it
/// does when the watcher loses events. The TODO count and dead code wait for
/// that comparison as they wait for a build, and report themselves pending if
/// it outlasts their wait, so a count from before the change is never reported
/// as current.
fn catch_up_index_store_with_disk(
    ctx: &AppContext,
    project_root: &Path,
    deadline: InspectRequestDeadline,
) {
    let config = ctx.config();
    if !config.inspect.category_enabled(InspectCategory::Todos)
        && !config.inspect.category_enabled(InspectCategory::DeadCode)
    {
        return;
    }
    let started = Instant::now();
    let caught_up = watcher_caught_up(ctx, project_root, deadline);
    if !caught_up {
        ctx.data_rescan();
    }
    crate::slog_info!(
        "perf inspect_watcher_catch_up: caught_up={caught_up} ms={}",
        started.elapsed().as_millis()
    );
}

/// Whether every change the watcher of `project_root` was sent before this
/// call has been recorded in the index store (see
/// [`catch_up_index_store_with_disk`]).
fn watcher_caught_up(
    ctx: &AppContext,
    project_root: &Path,
    deadline: InspectRequestDeadline,
) -> bool {
    if !ctx.watcher_runtime_active() {
        return false;
    }
    let (flush, counters) = {
        let counters = ctx.watcher_counters();
        // The watcher acknowledges flush markers only once the journal shell
        // commands use to report changed files exists, so create it as a
        // command does.
        counters
            .bash_changes
            .get_or_init(|| Arc::new(crate::bash_changed_files::Journal::default()));
        (Arc::clone(&counters.bash_flush), counters)
    };
    let root = std::fs::canonicalize(project_root).unwrap_or_else(|_| project_root.to_path_buf());
    let flush_deadline = deadline
        .work_at()
        .min(Instant::now() + crate::watcher_backend::flush::BASH_FLUSH_LIMIT);
    if !flush.wait(&root, flush_deadline) {
        return false;
    }
    // The watcher has taken in every earlier event, but may still hold its
    // paths in its flush window or the dispatch channel; the dispatch thread's
    // drain is what records them in the store. The window is read first: it
    // empties only after its paths are in the channel.
    let settle_deadline = deadline
        .work_at()
        .min(Instant::now() + WATCHER_CATCH_UP_LIMIT);
    loop {
        if !counters.flush_window_holds_paths() && !ctx.watcher_has_undelivered_changes() {
            return true;
        }
        if Instant::now() >= settle_deadline || inspect_cancellation_requested() {
            return false;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn run_blocking_inspect_body(
    req: &RawRequest,
    ctx: &AppContext,
    snapshot: &InspectSnapshot,
    scope: &ParsedScope,
    applicability: ApplicableServerSnapshot,
    reports_diagnostics: bool,
    head_session: bool,
    phase_log: InspectPhaseLog,
    deadline: InspectRequestDeadline,
    timeout_payload: Option<&InspectTimeoutPayload>,
) -> Response {
    let sections = parse_sections(req.params.get("sections"))
        .expect("inspect sections were validated during preflight");
    let reported_categories = || {
        sections
            .reported_categories(!scope.roots.is_empty())
            .copied()
    };
    let interrupted =
        |reason| build_inspect_terminal(&req.id, &phase_log, InspectTerminal::Interrupted(reason));
    if inspect_cancellation_requested() {
        return interrupted("cancelled before the inspect body started");
    }
    if !deadline.has_work_budget() {
        return build_inspect_terminal(
            &req.id,
            &phase_log,
            request_deadline_terminal(next_phase(&applicability), deadline),
        );
    }
    let applicability_wait_ran_out =
        reports_diagnostics && wait_for_project_applicability_walk(ctx, deadline);
    if inspect_cancellation_requested() {
        return interrupted("cancelled while waiting for the project applicability walk");
    }
    let (stat_scope, checkout) = if !scope.roots.is_empty() && sections.diagnostics_only() {
        (
            InspectStatScope::Diagnostics {
                snapshot,
                scope: &scope.job,
                include_tests: include_inspect_tests(req),
            },
            None,
        )
    } else {
        catch_up_index_store_with_disk(ctx, &snapshot.project_root, deadline);
        if inspect_cancellation_requested() {
            return interrupted("cancelled while waiting for the index store to catch up");
        }
        (
            InspectStatScope::Project(&snapshot.project_root),
            ctx.data_checkout(),
        )
    };
    let initial_stats = match stat_scope.capture(deadline, checkout, true) {
        _ if inspect_cancellation_requested() => {
            return interrupted("cancelled during the initial file census");
        }
        Ok(snapshot) => snapshot,
        Err(detail) if detail.contains("inspect_request_timeout") => {
            return build_inspect_terminal(
                &req.id,
                &phase_log,
                request_deadline_terminal(next_phase(&applicability), deadline),
            );
        }
        Err(detail) => {
            return build_inspect_terminal(
                &req.id,
                &phase_log,
                InspectTerminal::PhaseFailed {
                    failed_phase: None,
                    failure_reason: "inspect_not_fresh",
                    failure_detail: Some(detail),
                },
            );
        }
    };
    let short_circuit_to_stat =
        wait_at_deferred_inspect_body_gate_for_test(deadline, &req.id, false);
    delay_inspect_body_from_env_for_test(deadline);
    if inspect_cancellation_requested() {
        return interrupted("cancelled after the initial file census");
    }
    if !deadline.has_work_budget() {
        return build_inspect_terminal(
            &req.id,
            &phase_log,
            request_deadline_terminal(next_phase(&applicability), deadline),
        );
    }
    if short_circuit_to_stat {
        let terminal = match verify_final_root_stats(
            &stat_scope,
            &initial_stats,
            &phase_log,
            deadline,
            reported_categories(),
        ) {
            Ok(()) => InspectTerminal::Fresh(serde_json::json!({}), sections),
            Err(terminal) => terminal,
        };
        return build_inspect_terminal(&req.id, &phase_log, terminal);
    }

    let PreparedInspectLsp {
        outcomes: start_outcomes,
        gaps: producer_wait_gaps,
        rust_checks,
    };
    let (prepared, retained_diagnostics) = match lsp_start::collect_inspect_lsp(
        req,
        ctx,
        snapshot,
        scope,
        &applicability,
        head_session && reports_diagnostics,
        &phase_log,
        deadline,
    ) {
        Ok(prepared) => prepared,
        Err(terminal) => return build_inspect_terminal(&req.id, &phase_log, terminal),
    };
    PreparedInspectLsp {
        outcomes: start_outcomes,
        gaps: producer_wait_gaps,
        rust_checks,
    } = prepared;
    // A walk that finished while the servers were settling no longer leaves
    // diagnostics undetermined.
    let applicability_walk_pending =
        applicability_wait_ran_out && ctx.project_applicability_walk_running();
    let mut response = handle_inspect_payload(
        req,
        ctx,
        Some(snapshot),
        true,
        applicability.server_keys.is_empty(),
        &start_outcomes.failures,
        &applicability.not_applicable,
        &start_outcomes.successful,
        &producer_wait_gaps,
        applicability_walk_pending,
        Some(&phase_log),
        Some(deadline),
        Some(&initial_stats),
        timeout_payload,
        rust_checks,
        retained_diagnostics,
    );
    if response.data["inspect_terminal"] == "interrupted" {
        return response;
    }
    if inspect_cancellation_requested() {
        return interrupted("cancelled after collecting the inspect payload");
    }
    if !response.success && inspect_failure_reason(&response) == "inspect_request_timeout" {
        return build_inspect_terminal(
            &req.id,
            &phase_log,
            InspectTerminal::PhaseFailed {
                failed_phase: failed_phase_from_response(&response)
                    .or_else(|| phase_log.in_flight_entry()),
                failure_reason: "inspect_request_timeout",
                failure_detail: response
                    .data
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        );
    }
    match verify_response_stats(
        &mut response,
        &stat_scope,
        &initial_stats,
        &phase_log,
        deadline,
        reported_categories(),
    ) {
        Ok(true) => {}
        Ok(false) => {
            return build_inspect_terminal(
                &req.id,
                &phase_log,
                InspectTerminal::Fresh(response.data, sections),
            )
        }
        Err(terminal) => return build_inspect_terminal(&req.id, &phase_log, terminal),
    }
    if inspect_cancellation_requested() {
        return interrupted("cancelled during final stat verification");
    }
    if response.success {
        build_inspect_terminal(
            &req.id,
            &phase_log,
            InspectTerminal::Fresh(response.data, sections),
        )
    } else {
        build_inspect_terminal(
            &req.id,
            &phase_log,
            InspectTerminal::PhaseFailed {
                failed_phase: failed_phase_from_response(&response)
                    .or_else(|| phase_log.in_flight_entry()),
                failure_reason: inspect_failure_reason(&response),
                failure_detail: response
                    .data
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            },
        )
    }
}

/// Preserve collected results when only the final filesystem fence times out.
/// `false` means final root-stat verification timed out, so the incomplete
/// response includes a freshness gap.
fn verify_response_stats(
    response: &mut Response,
    stat_scope: &InspectStatScope<'_>,
    initial_stats: &InspectRootStatSnapshot,
    phase_log: &InspectPhaseLog,
    deadline: InspectRequestDeadline,
    categories: impl Iterator<Item = InspectCategory>,
) -> Result<bool, InspectTerminal> {
    if let Err(terminal) =
        verify_final_root_stats(stat_scope, initial_stats, phase_log, deadline, categories)
    {
        if response.success
            && matches!(
                &terminal,
                InspectTerminal::PhaseFailed {
                    failure_reason: "inspect_request_timeout",
                    ..
                }
            )
        {
            response.data["complete"] = Value::Bool(false);
            let gap = serde_json::json!({"kind": "stat_verification_incomplete",
                 "reason": format!("file freshness verification exceeded the request budget{}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", ""))});
            if !response.data["gaps"].is_array() {
                response.data["gaps"] = serde_json::json!([]);
            }
            response.data["gaps"].as_array_mut().unwrap().push(gap);
            return Ok(false);
        }
        return Err(terminal);
    }
    Ok(true)
}

/// Wait for every successfully started producer to settle before the payload
/// reads the warm store: a producer settles once it holds a current
/// authoritative (non-stale, non-provisional) report or stops warming
/// (declares quiescence). With `wait_for_rust_check`, a rust-analyzer
/// producer must also have no `cargo check` running or just requested (an
/// edit's save starts one): until it finishes, the compiler errors in the
/// store describe the files before the edit. Events are drained with the
/// manager lock held only for the drain and the checks, so producers keep
/// publishing while the wait ticks. Cancellation and the bounded phase
/// deadline are checked at every tick. At the deadline, retain observations
/// and name only the unsettled producers.
fn wait_for_root_quiescence(
    ctx: &AppContext,
    expected: &[ServerKey],
    deadline: InspectRequestDeadline,
    wait_for_rust_check: bool,
) -> Result<
    (
        Vec<AcceptedDiagnosticSnapshot>,
        bool,
        Vec<(ServerKey, String)>,
    ),
    String,
> {
    let started = Instant::now();
    let wait_until = deadline.phase_deadline(INSPECT_PHASE_WAIT_CAP);
    let saved = ctx.lsp_saved_rust_checks(
        wait_until.min(Instant::now() + crate::lsp::completed_rust_check::BUDGET),
    );
    let expected = expected
        .iter()
        .filter(|key| !saved.contains_key(*key))
        .cloned()
        .collect::<Vec<_>>();
    let expected = expected.as_slice();
    let mut accepted_snapshots = Vec::new();
    let mut blocked = false;
    let rust_check_state = |lsp: &crate::lsp::manager::LspManager, server: &ServerKey| {
        if wait_for_rust_check {
            lsp.rust_check_state(server)
        } else {
            RustCheckState::Current
        }
    };
    if wait_for_rust_check {
        let mut lsp = ctx.lsp();
        for server in expected {
            lsp.rearm_unreported_rust_check(server);
        }
    }
    loop {
        if inspect_cancellation_requested() {
            return Err("inspect request cancelled during LSP quiescence".to_string());
        }
        accepted_snapshots.extend(ctx.lsp().drain_events().accepted_snapshots);
        let settled = root_producers_settled(ctx, expected);
        // A check that was expected and did not begin by its deadline is not
        // waited for: its results are unknown however long this waits.
        let checking = {
            let lsp = ctx.lsp();
            expected
                .iter()
                .any(|server| rust_check_state(&lsp, server) == RustCheckState::Running)
        };
        if (settled && !checking) || Instant::now() >= wait_until {
            let lsp = ctx.lsp();
            let gaps = expected
                .iter()
                .filter_map(|server| {
                    if !lsp.producer_has_settled(server) {
                        Some((server.clone(), indexing_wait_reason(started.elapsed())))
                    } else if rust_check_state(&lsp, server) != RustCheckState::Current {
                        Some((server.clone(), lsp.rust_check_running_reason(server)))
                    } else {
                        None
                    }
                })
                .collect();
            return Ok((accepted_snapshots, blocked, gaps));
        }
        blocked = true;
        let remaining = wait_until.saturating_duration_since(Instant::now());
        std::thread::sleep(Duration::from_millis(50).min(remaining));
    }
}

fn root_producers_settled(ctx: &AppContext, expected: &[ServerKey]) -> bool {
    // Authoritative-report predicates reject watcher-stale and provisional
    // entries, so delivered file events invalidate this wait immediately. File
    // delivery is asynchronous, however; the terminal StatVerification phase
    // compares the scanned file set directly and closes that latency window.
    // Settlement ends the producer wait, not the authority obligation. The
    // diagnostics collection rechecks reports and compiler progress and names
    // missing results as gaps instead of certifying a quiescent empty store.
    ctx.lsp().producers_settled(expected)
}

fn next_phase(applicability: &ApplicableServerSnapshot) -> Option<InspectPhaseEntry> {
    applicability
        .server_keys
        .first()
        .map(|server| InspectPhaseEntry::lsp(InspectPhaseId::LspStart, server))
        .or_else(|| {
            InspectCategory::active()
                .iter()
                .copied()
                .find(|category| category.is_tier2())
                .map(|category| InspectPhaseEntry::category(InspectPhaseId::Tier2Rescan, category))
        })
}

fn request_deadline_terminal(
    failed_phase: Option<InspectPhaseEntry>,
    deadline: InspectRequestDeadline,
) -> InspectTerminal {
    let phase = failed_phase
        .as_ref()
        .map(|entry| entry.id)
        .unwrap_or(InspectPhaseId::Tier2Rescan);
    InspectTerminal::PhaseFailed {
        failed_phase,
        failure_reason: "inspect_request_timeout",
        failure_detail: Some(deadline.timeout_detail(phase)),
    }
}

fn failed_phase_from_response(response: &Response) -> Option<InspectPhaseEntry> {
    let phase = match response.data.get("failed_phase")?.as_str()? {
        "tier2_rescan" => InspectPhaseId::Tier2Rescan,
        "callgraph_ready" => InspectPhaseId::CallgraphReady,
        "stat_verification" => InspectPhaseId::StatVerification,
        _ => return None,
    };
    let category = response.data.get("category")?.as_str()?.parse().ok()?;
    Some(InspectPhaseEntry::category(phase, category))
}

fn quiescence_failure_reason(message: &str) -> &'static str {
    if message.contains("inspect_request_timeout") {
        "inspect_request_timeout"
    } else if message.contains("lsp_quiescence_timeout") {
        "lsp_quiescence_timeout"
    } else {
        "inspect_not_fresh"
    }
}

fn inspect_failure_reason(response: &Response) -> &'static str {
    let message = response
        .data
        .get("message")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if response.data.get("failure_reason").and_then(Value::as_str)
        == Some("inspect_request_timeout")
        || message.contains("inspect_request_timeout")
    {
        "inspect_request_timeout"
    } else if message.contains("writer_lease_timeout") {
        "writer_lease_timeout"
    } else if message.contains("cold_build_limiter_timeout") {
        "cold_build_limiter_timeout"
    } else if message.contains("inspect_phase_timeout") {
        "inspect_phase_timeout"
    } else if message.contains("lsp_quiescence_timeout") {
        "lsp_quiescence_timeout"
    } else {
        "inspect_not_fresh"
    }
}

fn finish_start_phases(
    starts: Vec<(
        crate::lsp::roots::ServerKey,
        crate::inspect::phase_log::InspectPhaseHandle,
    )>,
    outcomes: &ApplicableServerStartOutcomes,
) {
    for (server, phase) in starts {
        if outcomes.deadline_exceeded.as_ref() == Some(&server)
            || (!outcomes.successful.contains(&server)
                && !outcomes
                    .failures
                    .iter()
                    .any(|failure| failure.server_key == server))
        {
            phase.fail("producer was not started before the inspect request deadline");
        } else if let Some(failure) = outcomes
            .failures
            .iter()
            .find(|failure| failure.server_key == server)
        {
            // A producer failure is complete evidence about that producer, not a
            // request-wide phase failure. Other producers must still be reported.
            phase.fail(failure.reason());
        } else {
            phase.complete();
        }
    }
}

fn applicability_failure_reason(error: &ApplicabilityResolutionError) -> &'static str {
    match error {
        ApplicabilityResolutionError::RequestDeadline { .. } => "inspect_request_timeout",
        ApplicabilityResolutionError::RootUnreadable { .. }
        | ApplicabilityResolutionError::EntryLimitReached { .. } => {
            "applicability_resolution_failed"
        }
    }
}

fn applicability_failure_detail(error: ApplicabilityResolutionError) -> String {
    match error {
        ApplicabilityResolutionError::RootUnreadable { root, reason } => {
            format!("cannot resolve {}: {reason}", root.display())
        }
        ApplicabilityResolutionError::EntryLimitReached { root, entries } => format!(
            "cannot resolve {}: applicability walk incomplete: entry limit {entries} reached",
            root.display()
        ),
        ApplicabilityResolutionError::RequestDeadline { root } => format!(
            "inspect_request_timeout: producer discovery for {} exceeded the shared request deadline",
            root.display()
        ),
    }
}

#[allow(dead_code)]
enum InspectTerminal {
    Fresh(Value, Sections),
    Interrupted(&'static str),
    PhaseFailed {
        failed_phase: Option<InspectPhaseEntry>,
        failure_reason: &'static str,
        failure_detail: Option<String>,
    },
}

/// Completion is about every reported category, not just language servers.
/// Sections and topK select detail rows; neither changes which results count.
fn partial_terminal_reason(payload: &Map<String, Value>, sections: &Sections) -> Option<String> {
    partial_reason_from_parts(&incomplete_result_parts(payload, sections))
}

#[derive(serde::Serialize, serde::Deserialize)]
struct InspectIncompleteReason {
    requested: bool,
    diagnostic: bool,
    text: String,
    /// Whether another inspect could resolve this gap without a change to
    /// checker configuration or policy.
    retryable: bool,
}

fn incomplete_result_parts(
    payload: &Map<String, Value>,
    sections: &Sections,
) -> Vec<InspectIncompleteReason> {
    let mut parts = payload
        .get("summary")
        .and_then(Value::as_object)
        .map(|summary| incomplete_summary_parts(summary, sections))
        .unwrap_or_default();
    for gap in payload
        .get("gaps")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        // Category gaps are already explained by their summary. Final checkout
        // and stat-verification gaps have no category and must also count.
        if gap.get("categories").is_some() {
            continue;
        }
        let label = match gap["kind"].as_str() {
            Some("view_pending") => "callgraph view pending",
            Some("stat_verification_incomplete") => "file freshness unverified",
            _ => "analysis incomplete",
        };
        let reason = gap["reason"].as_str().unwrap_or("analysis did not finish");
        let reason = format!("{label}: {}", compact_inspect_reason(reason));
        if !parts.iter().any(|existing| existing.text == reason) {
            parts.push(InspectIncompleteReason {
                diagnostic: false,
                requested: false,
                text: reason,
                retryable: true,
            });
        }
    }
    if parts.is_empty() && payload.get("complete").and_then(Value::as_bool) == Some(false) {
        parts.push(InspectIncompleteReason {
            diagnostic: false,
            requested: false,
            text: "analysis incomplete: no complete report".to_string(),
            retryable: true,
        });
    }
    parts.sort_by_key(|part| {
        (
            !part.requested,
            part.diagnostic,
            if part.diagnostic { 0 } else { part.text.len() },
        )
    });
    parts
}

/// Finalization can add freshness gaps after scanners have answered. Keep the
/// structured state and the already rendered status line in sync at that point.
fn set_inspect_completion(payload: &mut Map<String, Value>, sections: &Sections) {
    let partial = partial_terminal_reason(payload, sections);
    payload.insert("complete".to_string(), Value::Bool(partial.is_none()));
    payload.insert(
        "inspect_terminal".to_string(),
        serde_json::json!(if partial.is_some() {
            "partial"
        } else {
            "fresh"
        }),
    );
    text_gaps::update_status(payload, sections);
    match partial {
        Some(reason) => {
            payload.insert("partial_reason".to_string(), Value::String(reason));
        }
        None => {
            payload.remove("partial_reason");
        }
    }
}

pub(crate) fn attach_tool_call_watcher_gap(
    ctx: &AppContext,
    generation: u64,
    req: &RawRequest,
    response: &mut Response,
    gap: Option<crate::response_finalize::WatcherQueryGap>,
) {
    crate::response_finalize::finish_watcher_query(ctx, generation, response, gap);
    if gap.is_some() && response.success {
        if let Some(payload) = response.data.as_object_mut() {
            let sections = parse_sections(req.params.get("sections"))
                .expect("inspect sections were validated during preflight");
            set_inspect_completion(payload, &sections);
        }
    }
}

fn category_is_incomplete(value: &Value) -> bool {
    value.get("complete").and_then(Value::as_bool) == Some(false)
        || value.get("unavailable").and_then(Value::as_bool) == Some(true)
        || value.get("callgraph_available").and_then(Value::as_bool) == Some(false)
}

fn compact_inspect_reason(reason: &str) -> String {
    reason
        .trim_end_matches("; retry aft_inspect.")
        .trim_end_matches("; retry aft_inspect")
        .trim_end_matches("; retry inspect.")
        .trim_end_matches("; retry inspect")
        .trim_end_matches("; retry")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

mod coverage_page;
mod gap_render;
#[cfg(test)]
mod readable_output_tests;
pub(super) mod text_gaps;
use gap_render::{
    attach_complexity_size_skips, dead_code_callgraph_observation, git_withheld_dead_code,
    incomplete_analysis_reason, incomplete_analysis_reason_with_files,
    render_complexity_skipped_files,
};

const MAX_PARSE_FAILURE_FILES: usize = 5;

fn incomplete_category_gaps(category: InspectCategory, value: &Value) -> Vec<Value> {
    if let Some(gaps) = value
        .get("gaps")
        .and_then(Value::as_array)
        .filter(|gaps| !gaps.is_empty())
    {
        return gaps.clone();
    }
    let reason = if category == InspectCategory::Diagnostics {
        "no authoritative report".to_string()
    } else {
        incomplete_analysis_reason(value)
    };
    vec![serde_json::json!({"kind": "analysis_incomplete", "reason": reason})]
}

/// Requested causes precede other causes; scanner reasons remain compact and
/// diagnostic causes retain first-seen root order within each priority group.
fn incomplete_summary_parts(
    summary: &Map<String, Value>,
    sections: &Sections,
) -> Vec<InspectIncompleteReason> {
    let mut groups = Vec::<(String, Vec<String>, bool)>::new();
    let mut scoped_skips = Vec::new();
    for (category, value) in summary {
        if category == "diagnostics" || !category_is_incomplete(value) {
            continue;
        }
        if value["not_computed"] == true {
            scoped_skips.push(text_gaps::label(category));
            continue;
        }
        let label = category.replace('_', " ");
        let requested = sections
            .detail_categories
            .iter()
            .any(|selected| selected.as_str() == category);
        let reason = match value.pointer("/building/state").and_then(Value::as_str) {
            Some("building") => "still building".to_string(),
            Some("rebuilding") => "still rebuilding".to_string(),
            Some(state) => format!("still building ({})", state.replace('_', " ")),
            None => {
                let reason = if value
                    .get("parse_errors")
                    .and_then(Value::as_array)
                    .is_some_and(|files| !files.is_empty())
                {
                    incomplete_analysis_reason_with_files(value, false)
                } else {
                    value
                        .get("gaps")
                        .and_then(Value::as_array)
                        .and_then(|gaps| gaps.first())
                        .and_then(|gap| gap["reason"].as_str())
                        .map(compact_inspect_reason)
                        .unwrap_or_else(|| incomplete_analysis_reason(value))
                };
                let status =
                    if value["unavailable"] == true || value["callgraph_available"] == false {
                        "unavailable"
                    } else {
                        "incomplete"
                    };
                format!("{status}: {reason}")
            }
        };
        let reason = compact_inspect_reason(&reason);
        if let Some((_, labels, group_requested)) =
            groups.iter_mut().find(|(cause, _, _)| cause == &reason)
        {
            labels.push(label);
            *group_requested |= requested;
        } else {
            groups.push((reason, vec![label], requested));
        }
    }
    let mut parts = groups
        .into_iter()
        .map(|(reason, labels, requested)| InspectIncompleteReason {
            requested,
            diagnostic: false,
            text: format!("{} {reason}", labels.join(", ")),
            retryable: true,
        })
        .collect::<Vec<_>>();
    if !scoped_skips.is_empty() {
        parts.push(InspectIncompleteReason {
            requested: true,
            diagnostic: false,
            text: text_gaps::scoped_skip_line(&scoped_skips),
            retryable: false,
        });
    }
    parts.sort_by_key(|part| part.text.len());
    if let Some(causes) = summary
        .get("diagnostics")
        .and_then(diagnostics_unknown_causes)
    {
        parts.extend(causes.into_iter().map(|mut part| {
            part.requested = sections.includes(InspectCategory::Diagnostics);
            part
        }));
    }
    parts.sort_by_key(|part| !part.requested);
    parts
}

fn partial_summary_reason(summary: &Map<String, Value>, sections: &Sections) -> Option<String> {
    let parts = incomplete_summary_parts(summary, sections);
    partial_reason_from_parts(&parts)
}

fn inspect_header_part_count(parts: &[InspectIncompleteReason]) -> usize {
    // Explicitly requested causes must not disappear behind the preview cap.
    MAX_INSPECT_HEADER_PARTS.max(parts.iter().filter(|part| part.requested).count())
}

fn partial_reason_from_parts(parts: &[InspectIncompleteReason]) -> Option<String> {
    if parts.is_empty() {
        return None;
    }
    let mut diagnostic_label_shown = false;
    // Headline cap, registered as an exclusion in list_surfaces.rs.
    let mut shown = parts
        .iter()
        .take(inspect_header_part_count(parts))
        .map(|part| {
            if part.diagnostic && !diagnostic_label_shown {
                diagnostic_label_shown = true;
                format!("diagnostics unknown: {}", part.text)
            } else {
                part.text.clone()
            }
        })
        .collect::<Vec<_>>();
    if parts.len() > shown.len() {
        shown.push(format!("+{} more", parts.len() - shown.len()));
    }
    Some(if parts.iter().any(|part| part.retryable) {
        format!(
            "{}{}.",
            shown.join("; "),
            aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", "")
        )
    } else {
        shown.join("; ")
    })
}

#[cfg(test)]
mod reply_tests {
    #[test]
    fn reply_catalog_partial_inspect_reason() {
        let part = super::InspectIncompleteReason {
            requested: true,
            diagnostic: false,
            text: "still checking aft_inspect.rs".into(),
            retryable: true,
        };
        aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
            let inspect = if bare { "inspect" } else { "aft_inspect" };
            assert_eq!(
                super::partial_reason_from_parts(std::slice::from_ref(&part)).unwrap(),
                format!("still checking aft_inspect.rs; retry {inspect}."),
                "{catalog}"
            );
        });
    }
}

fn diagnostics_unknown_causes(diagnostics: &Value) -> Option<Vec<InspectIncompleteReason>> {
    if diagnostics.get("complete").and_then(Value::as_bool) != Some(false) {
        return None;
    }
    if let Some(causes) = diagnostics.pointer("/gap_summary/causes") {
        if let Ok(causes) = serde_json::from_value(causes.clone()) {
            return Some(causes);
        }
    }
    let gaps = diagnostics
        .get("gaps")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    struct Cause<'a> {
        producer: &'a str,
        root: &'a str,
        reason: &'a str,
        files: usize,
        retryable: bool,
        suggestion: Option<&'a str>,
    }
    let mut causes = Vec::<Cause<'_>>::new();
    // Producer gaps are the primary explanation; uncovered files add counts
    // to that explanation rather than restating it with slightly different words.
    for uncovered in [false, true] {
        for gap in gaps {
            if (gap["kind"] == "uncovered_file") != uncovered {
                continue;
            }
            let cause = if uncovered {
                gap.get("cause").unwrap_or(gap)
            } else {
                gap
            };
            let producer = cause["producer"].as_str().unwrap_or("unknown producer");
            let root = cause["root"].as_str().unwrap_or("");
            let reason = cause["reason"]
                .as_str()
                .unwrap_or("no authoritative report");
            let retryable = !matches!(
                cause["reason_code"].as_str(),
                Some(
                    "cargo_check_disabled_for_worker"
                        | crate::inspect::diagnostics_category::UNSUPPORTED_DIAGNOSTICS_REASON_CODE
                        | crate::inspect::diagnostics_category::EXCLUDED_BY_TSCONFIG_REASON_CODE
                        | OUTSIDE_PROJECT_REASON_CODE
                )
            ) && crate::lsp::server_start::rights_gap(reason)
                .is_none_or(|gap| gap.retryable);
            let files = if uncovered {
                1
            } else {
                gap.get("affected_files")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len)
            };
            if let Some(existing) = causes.iter_mut().find(|entry| {
                entry.producer == producer
                    && entry.retryable == retryable
                    && (entry.root == root || entry.root.is_empty() || root.is_empty())
            }) {
                existing.files += files;
                if existing.root.is_empty() {
                    existing.root = root;
                }
            } else {
                causes.push(Cause {
                    producer,
                    root,
                    reason,
                    files,
                    retryable,
                    suggestion: cause["suggestion"].as_str(),
                });
            }
        }
    }
    let mut explanations = causes
        .into_iter()
        .map(|cause| {
            let producer = if cause.producer == "rust" {
                "rust-analyzer"
            } else {
                cause.producer
            };
            let reason = cause
                .reason
                .strip_prefix("still checking: ")
                .unwrap_or(cause.reason);
            let reason = reason
                .strip_prefix(&format!("{producer}: "))
                .unwrap_or(reason);
            let reason = compact_inspect_reason(reason);
            let root = if cause.root.is_empty() {
                String::new()
            } else {
                format!(" @ {}", cause.root)
            };
            let count = match cause.files {
                0 => String::new(),
                1 => " (1 file)".to_string(),
                n => format!(" ({n} files)"),
            };
            let mut text = compact_inspect_reason(&format!("{producer}{root}: {reason}{count}"));
            if !cause.retryable {
                if let Some(suggestion) = cause.suggestion {
                    text = format!("{}. {suggestion}", text.trim_end_matches('.'));
                }
            }
            InspectIncompleteReason {
                diagnostic: true,
                requested: false,
                text,
                retryable: cause.retryable,
            }
        })
        .collect::<Vec<_>>();
    if explanations.is_empty() {
        explanations.push(InspectIncompleteReason {
            diagnostic: true,
            requested: false,
            text: "no authoritative report".to_string(),
            retryable: true,
        });
    }
    Some(explanations)
}

fn build_inspect_terminal(
    request_id: &str,
    log: &InspectPhaseLog,
    terminal: InspectTerminal,
) -> Response {
    let (phases, blocking_waited) = log.terminal_inputs();
    match terminal {
        InspectTerminal::Fresh(mut payload, sections) => {
            let Some(payload) = payload.as_object_mut() else {
                return Response::error(
                    request_id,
                    "inspect_terminal_invalid",
                    "inspect payload was not an object",
                );
            };
            set_inspect_completion(payload, &sections);
            payload.insert(
                "wait_stamp".to_string(),
                serde_json::json!({
                    "text": format_wait_text(&phases, blocking_waited),
                    "phases": phases,
                }),
            );
            Response::success(request_id, Value::Object(payload.clone()))
        }
        InspectTerminal::Interrupted(reason) => {
            log_inspect_interrupted(request_id, reason);
            Response {
                id: request_id.to_string(),
                success: false,
                data: serde_json::json!({"inspect_terminal": "interrupted", "completed_phases": phases}),
                notices: Default::default(),
            }
        }
        InspectTerminal::PhaseFailed {
            failed_phase,
            failure_reason,
            failure_detail,
        } => {
            let mut data = serde_json::json!({
                "inspect_terminal": "phase_failed",
                "completed_phases": phases,
                "failure_reason": failure_reason,
            });
            if let Some(phase) = failed_phase {
                data["failed_phase"] = serde_json::json!(phase.id);
                if let Some(producer) = phase.producer {
                    data["producer"] = Value::String(producer);
                }
                if let Some(category) = phase.category {
                    data["category"] = Value::String(category);
                }
            }
            if let Some(detail) = failure_detail {
                data["failure_detail"] = Value::String(detail);
            }
            Response {
                id: request_id.to_string(),
                success: false,
                data,
                notices: Default::default(),
            }
        }
    }
}

/// Answers the retired `inspect_tier2_run` request with success and does
/// nothing. Plugin builds from before whole-repository analyses became
/// on-demand-only send it when a session goes idle, until their host reloads
/// the plugin; answering success keeps them from logging a failure each time.
/// Remove this handler, and its dispatch entry, in the next release.
pub fn handle_inspect_tier2_run(req: &RawRequest, _ctx: &AppContext) -> Response {
    Response::success(
        &req.id,
        serde_json::json!({
            "queued_categories": [],
            "in_flight_categories": [],
            "errors": [],
        }),
    )
}

trait ResponseIdExt {
    fn with_id(self, id: &str) -> Self;
}

impl ResponseIdExt for Response {
    fn with_id(mut self, id: &str) -> Self {
        self.id = id.to_string();
        self
    }
}

#[derive(Debug, Clone)]
struct Sections {
    detail_categories: BTreeSet<InspectCategory>,
}

impl Sections {
    fn summary_only() -> Self {
        Self {
            detail_categories: BTreeSet::new(),
        }
    }

    fn all() -> Self {
        Self {
            detail_categories: InspectCategory::active().iter().copied().collect(),
        }
    }

    fn includes(&self, category: InspectCategory) -> bool {
        self.detail_categories.contains(&category)
    }

    // Explicit scoped selection filters Tier-2 at both collection and reporting.
    // Tier-1 retains its existing off and not_requested summary entries.
    fn reported_categories(
        &self,
        scoped: bool,
    ) -> impl Iterator<Item = &'static InspectCategory> + '_ {
        InspectCategory::active().iter().filter(move |category| {
            !scoped
                || !category.is_tier2()
                || self.detail_categories.is_empty()
                || self.includes(**category)
        })
    }

    fn diagnostics_only(&self) -> bool {
        self.detail_categories.len() == 1 && self.includes(InspectCategory::Diagnostics)
    }

    /// Whether a scoped request should collect diagnostics. Checking a file's
    /// compiler errors is the main reason to scope an inspect, so a request
    /// that names no sections still gets diagnostics. Only a request whose
    /// sections list other categories and leaves diagnostics out skips all
    /// language-server work and reports diagnostics as `not_requested`.
    fn requests_scoped_diagnostics(&self) -> bool {
        self.detail_categories.is_empty() || self.includes(InspectCategory::Diagnostics)
    }
}

fn build_snapshot(ctx: &AppContext) -> Result<InspectSnapshot, Response> {
    // Inspect's applicability and freshness passes walk the project before
    // scanner admission, so refuse broad roots before creating their snapshot.
    if ctx.root_too_broad() {
        return Err(Response::error(
            "inspect",
            "root_too_broad",
            "inspect: project-wide analysis is off for this broad root; open a project subdirectory",
        ));
    }
    if ctx.harness_opt().is_none() {
        return Err(Response::error(
            "inspect",
            "not_configured",
            format!(
                "inspect: configure must run before {} so the harness-scoped cache path is known",
                aft_base::host_tool_names::reply_tool_name("aft_inspect")
            ),
        ));
    }

    let config = ctx.config();
    let project_root = config
        .project_root
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
    // Normalized, not bare-canonical: the diagnostics collection filters
    // LSP-reported (normalized) paths against this root with starts_with,
    // so a Windows verbatim root here silently drops every diagnostic.
    let project_root = crate::path_identity::canonicalize_normalized(&project_root);
    Ok(InspectSnapshot::new_with_capabilities(
        project_root,
        ctx.inspect_dir(),
        config,
        ctx.symbol_cache(),
        ctx.inspect_writer(),
        ctx.callgraph_writer(),
    ))
}

fn finish_tier2_phases(
    outcome: &JobOutcome,
    callgraph_phase: Option<crate::inspect::phase_log::InspectPhaseHandle>,
    tier2_phase: Option<crate::inspect::phase_log::InspectPhaseHandle>,
) {
    match outcome {
        JobOutcome::Fresh { payload } => {
            if let Some(callgraph_phase) = callgraph_phase {
                if payload.get("callgraph_available").and_then(Value::as_bool) == Some(true)
                    || payload
                        .get("notes")
                        .and_then(Value::as_array)
                        .is_some_and(|notes| {
                            notes.iter().any(|note| {
                                note.as_str() == Some("callgraph_path_identity_mismatch")
                            })
                        })
                {
                    callgraph_phase.complete();
                } else {
                    callgraph_phase.fail("dead_code aggregate has no ready callgraph snapshot");
                }
            }
            if let Some(tier2_phase) = tier2_phase {
                if payload["status"] == "pending" {
                    let reason = payload["reason"].as_str().unwrap_or("callgraph_building");
                    tier2_phase.fail(format!(
                        "{reason}{}",
                        aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; retry ", "")
                    ));
                } else {
                    tier2_phase.complete();
                }
            }
        }
        JobOutcome::Failed { message } => {
            if let Some(callgraph_phase) = callgraph_phase {
                callgraph_phase.fail(message);
            }
            if let Some(tier2_phase) = tier2_phase {
                tier2_phase.fail(message);
            }
        }
        JobOutcome::Stale { .. } | JobOutcome::Pending { .. } => {
            if let Some(callgraph_phase) = callgraph_phase {
                callgraph_phase.fail("dead_code aggregate did not become fresh");
            }
            if let Some(tier2_phase) = tier2_phase {
                tier2_phase.fail("Tier-2 aggregate did not become fresh");
            }
        }
    }
}

fn receive_tier2_completion_until(
    rx: std::sync::mpsc::Receiver<JobOutcome>,
    manager: &crate::inspect::InspectManager,
    category: InspectCategory,
    deadline: std::time::Instant,
    request_deadline: Option<InspectRequestDeadline>,
) -> Option<JobOutcome> {
    let mut progress = manager.work_progress(category);
    loop {
        let next = manager.work_progress(category);
        if next.is_some() && next != progress {
            progress = next;
            crate::tool_progress::report();
        }
        // Another category may have used this wait's budget after the worker
        // finished. Keep an already published result even at the deadline.
        if let Ok(outcome) = rx.try_recv() {
            return Some(outcome);
        }
        let now = std::time::Instant::now();
        if now >= deadline {
            if category == InspectCategory::DeadCode {
                if let Some(reason) = manager.dead_code_pending_reason() {
                    return Some(JobOutcome::Fresh {
                        payload: serde_json::json!({
                            "status": "pending", "reason": reason, "complete": false,
                        }),
                    });
                }
            }
            if request_deadline.is_some_and(|request| now >= request.work_at()) {
                return Some(JobOutcome::Failed {
                    message: request_deadline
                        .expect("checked request deadline")
                        .timeout_detail(InspectPhaseId::Tier2Rescan),
                });
            }
            return Some(JobOutcome::Failed {
                message: format!(
                    "inspect_phase_timeout: tier2 {} aggregate did not complete within its phase wait budget; builder_state={}",
                    category.as_str(),
                    manager.tier2_builder_state_detail(category),
                ),
            });
        }
        let wait = Duration::from_millis(50).min(deadline.saturating_duration_since(now));
        match rx.recv_timeout(wait) {
            Ok(outcome) => return Some(outcome),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                if inspect_cancellation_requested() {
                    return None;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                return Some(JobOutcome::Failed {
                    message: "inspect Tier-2 worker disconnected before completion".to_string(),
                });
            }
        }
    }
}

fn inspect_cancellation_requested() -> bool {
    crate::executor::current_job_cancellation()
        .is_some_and(|token| token.cancel_requested_before_commit())
}

fn log_inspect_interrupted(request_id: &str, reason: &str) {
    crate::slog_warn!("inspect interrupted: request_id={request_id:?} reason={reason}");
}

fn inspect_interrupted_response(
    request_id: &str,
    phase_log: Option<&InspectPhaseLog>,
    reason: &'static str,
) -> Response {
    if let Some(log) = phase_log {
        return build_inspect_terminal(request_id, log, InspectTerminal::Interrupted(reason));
    }
    log_inspect_interrupted(request_id, reason);
    Response::error(
        request_id,
        "inspect_interrupted",
        "inspect request was abandoned before completion",
    )
}

fn fresh_payloads(
    outcomes: &BTreeMap<InspectCategory, JobOutcome>,
    categories: impl IntoIterator<Item = &'static InspectCategory>,
) -> Result<BTreeMap<InspectCategory, Value>, String> {
    let mut payloads = BTreeMap::new();
    for category in categories {
        match outcomes.get(category) {
            Some(JobOutcome::Fresh { payload }) => {
                payloads.insert(*category, payload.clone());
            }
            Some(JobOutcome::Stale { .. }) => {
                return Err(format!("{} could not be stat-verified", category.as_str()));
            }
            Some(outcome @ JobOutcome::Pending { .. }) => {
                let mut message = format!("{} did not complete", category.as_str());
                if let Some(detail) = outcome.pending_detail() {
                    message.push_str(" (");
                    message.push_str(&detail);
                    message.push(')');
                }
                return Err(message);
            }
            Some(JobOutcome::Failed { message }) => {
                return Err(format!("{} failed: {message}", category.as_str()));
            }
            None => return Err(format!("{} did not produce an outcome", category.as_str())),
        }
    }
    Ok(payloads)
}

fn parse_top_k(params: &Value) -> Result<usize, String> {
    let Some(value) = params.get("topK").or_else(|| params.get("top_k")) else {
        return Ok(DEFAULT_TOP_K);
    };
    if value.is_null() || empty_string(value) {
        return Ok(DEFAULT_TOP_K);
    }
    let Some(top_k) = value.as_u64() else {
        return Err("inspect: topK must be a positive integer".to_string());
    };
    if top_k == 0 {
        return Err("inspect: topK must be greater than 0".to_string());
    }
    Ok((top_k as usize).min(MAX_TOP_K))
}

fn parse_offset(params: &Value) -> Result<usize, String> {
    match params.get("offset") {
        None | Some(Value::Null) => Ok(0),
        Some(value) => value
            .as_u64()
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or_else(|| "offset must be a non-negative integer".to_string()),
    }
}

fn parse_sections(value: Option<&Value>) -> Result<Sections, String> {
    let Some(value) = value else {
        return Ok(Sections::summary_only());
    };
    if value.is_null() || empty_string(value) || empty_array(value) {
        return Ok(Sections::summary_only());
    }

    let mut categories = BTreeSet::new();
    match value {
        Value::String(section) => add_section(section, &mut categories)?,
        Value::Array(sections) => {
            for section in sections {
                if section.is_null() || empty_string(section) {
                    continue;
                }
                let Some(section) = section.as_str() else {
                    return Err("inspect: sections array entries must be strings".to_string());
                };
                add_section(section, &mut categories)?;
            }
        }
        _ => return Err("inspect: sections must be a string or string array".to_string()),
    }

    if categories.len() == InspectCategory::active().len() {
        Ok(Sections::all())
    } else {
        Ok(Sections {
            detail_categories: categories,
        })
    }
}

fn diagnostics_selected(req: &RawRequest) -> bool {
    parse_sections(req.params.get("sections"))
        .is_ok_and(|sections| sections.requests_scoped_diagnostics())
}

fn scope_was_provided(value: Option<&Value>) -> bool {
    let Some(value) = value else {
        return false;
    };
    !(value.is_null() || empty_string(value) || empty_array(value))
}

fn add_section(section: &str, categories: &mut BTreeSet<InspectCategory>) -> Result<(), String> {
    let section = section.trim();
    if section.is_empty() {
        return Ok(());
    }
    if section == "all" {
        categories.extend(InspectCategory::active().iter().copied());
        return Ok(());
    }
    let category = section.parse::<InspectCategory>().map_err(|error| {
        let accepted = InspectCategory::active()
            .iter()
            .map(|category| category.as_str())
            .chain(std::iter::once("all"))
            .collect::<Vec<_>>()
            .join(", ");
        format!("inspect: {error}. Accepted sections: {accepted}. Omit sections for a summary.")
    })?;
    if !category.is_active() {
        return Err(format!(
            "inspect: category '{category}' is registered but disabled"
        ));
    }
    categories.insert(category);
    Ok(())
}

fn parse_scope(
    req: &RawRequest,
    ctx: &AppContext,
    project_root: &Path,
) -> Result<ParsedScope, Response> {
    let Some(value) = req.params.get("scope") else {
        return Ok(ParsedScope {
            job: JobScope::for_project(project_root.to_path_buf()).without_denied(),
            roots: Vec::new(),
        });
    };
    if value.is_null() || empty_string(value) || empty_array(value) {
        return Ok(ParsedScope {
            job: JobScope::for_project(project_root.to_path_buf()).without_denied(),
            roots: Vec::new(),
        });
    }

    let raw_scopes = match value {
        // Reject encoded arrays before joining them to the project root.
        Value::String(scope)
            if crate::subc_translate::inspect_scope_is_stringified_array(scope) =>
        {
            return Err(Response::error(
                &req.id,
                "invalid_request",
                "inspect: scope accepts one path string or a JSON array of paths; pass the array without quotes",
            ));
        }
        Value::String(scope) => vec![scope.clone()],
        Value::Array(scopes) => {
            let mut values = Vec::new();
            for scope in scopes {
                if scope.is_null() || empty_string(scope) {
                    continue;
                }
                let Some(scope) = scope.as_str() else {
                    return Err(Response::error(
                        &req.id,
                        "invalid_request",
                        "inspect: scope array entries must be strings",
                    ));
                };
                values.push(scope.to_string());
            }
            values
        }
        _ => {
            return Err(Response::error(
                &req.id,
                "invalid_request",
                "inspect: scope must be a string or string array",
            ));
        }
    };

    let mut roots = Vec::new();
    let mut missing = Vec::new();
    for scope in raw_scopes {
        let raw_path = PathBuf::from(&scope);
        let candidate = if raw_path.is_absolute() {
            raw_path
        } else {
            project_root.join(raw_path)
        };
        match ctx.validate_read_path(&req.id, req.session(), &candidate) {
            Ok(path) if path.exists() => {
                // Strip Windows' verbatim prefix for workspace and file membership checks.
                roots.push(crate::path_identity::canonicalize_normalized(&path));
            }
            Ok(_) => missing.push(scope),
            Err(response) if response.data["code"] == "path_not_found" => missing.push(scope),
            Err(response) => return Err(response),
        }
    }

    if !missing.is_empty() {
        let paths = missing
            .iter()
            .map(|path| format!("'{path}'"))
            .collect::<Vec<_>>()
            .join(", ");
        let (noun, verb) = if missing.len() == 1 {
            ("path", "does")
        } else {
            ("paths", "do")
        };
        return Err(Response::error(
            &req.id,
            "path_not_found",
            format!(
                "inspect: scope {noun} {paths} {verb} not exist (scope accepts one path string or an array of paths)"
            ),
        ));
    }

    roots.sort();
    roots.dedup();
    let mut job = JobScope::from_roots(project_root.to_path_buf(), roots.clone()).without_denied();
    if roots.iter().any(|root| !root.starts_with(project_root)) {
        job = job.with_outside_check(ctx.found_file_check(&req.id, req.session())?);
    }
    Ok(ParsedScope { job, roots })
}

fn scope_root_display(project_root: &Path, root: &Path) -> String {
    // Compare normalized copies: on Windows the canonical root carries the
    // verbatim prefix while a scope root may not, and mixed separators would
    // defeat a byte-wise strip and leak the absolute spelling into the reply.
    #[cfg(windows)]
    let (project_root, root) = (
        crate::windows_path::normalize_windows_path(project_root),
        crate::windows_path::normalize_windows_path(root),
    );
    #[cfg(windows)]
    let (project_root, root) = (project_root.as_path(), root.as_path());
    let relative = root.strip_prefix(project_root).unwrap_or(root);
    if relative.as_os_str().is_empty() {
        return ".".to_string();
    }
    let display = relative.to_string_lossy();
    #[cfg(windows)]
    return display.replace('\\', "/");
    #[cfg(not(windows))]
    display.into_owned()
}

#[cfg(test)]
fn build_inspect_payload(
    snapshot: &InspectSnapshot,
    payloads: &BTreeMap<InspectCategory, Value>,
    sections: &Sections,
    top_k: usize,
    ctx: &AppContext,
    scope: Option<(&[PathBuf], u64, bool)>,
) -> Value {
    let scope = scope.map(|(roots, count, complete)| (roots, count, complete.into()));
    build_inspect_payload_with_offset(snapshot, payloads, sections, top_k, 0, ctx, scope, None)
}

fn build_inspect_payload_with_offset(
    snapshot: &InspectSnapshot,
    payloads: &BTreeMap<InspectCategory, Value>,
    sections: &Sections,
    top_k: usize,
    offset: usize,
    ctx: &AppContext,
    scope: Option<ScopeInventory<'_>>,
    saved_scanner_state: Option<&Value>,
) -> Value {
    let scope_roots = scope.map(|(roots, _, _)| roots);
    let scope_files = scope.map(|(_, files, _)| files);
    let scope_complete = scope.is_none_or(|(_, _, completeness)| completeness.is_complete());
    let no_files_matched_scope = scope_files == Some(0) && scope_complete;
    let mut summary = Map::new();
    let mut details = Map::new();
    let mut gaps = Vec::new();

    for category in sections.reported_categories(scope.is_some()) {
        if !snapshot.config.inspect.category_enabled(*category) {
            summary.insert(
                category.as_str().to_string(),
                serde_json::json!({"off": true, "complete": true}),
            );
            continue;
        }
        // Each payload describes the current outcome, never unverified cached
        // findings. A cold build still in progress has an explicit count-free
        // pending payload rather than stale rows presented as current results.
        let payload = payloads
            .get(category)
            .expect("all active categories have a fresh inspect payload");
        if payload["status"] == "not_requested" {
            summary.insert(
                category.as_str().to_string(),
                serde_json::json!({"status": "not_requested"}),
            );
            continue;
        }
        if payload["status"] == "pending" {
            summary.insert(category.as_str().to_string(), payload.clone());
            continue;
        }
        if payload.get("not_computed").and_then(Value::as_bool) == Some(true) {
            let requested = sections.includes(*category);
            let mut category_summary = serde_json::json!({
                "not_computed": true, "complete": !requested,
                "reason": format!("not computed for scoped inspects{}", aft_base::host_tool_names::reply_tool_hint("aft_inspect", "; run ", " without scope"))
            });
            if requested {
                let gap = serde_json::json!({
                    "kind": "tier2_unavailable", "reason": category_summary["reason"],
                });
                category_summary["gaps"] = serde_json::json!([gap]);
                let mut gap = gap;
                gap["categories"] = serde_json::json!([category.as_str()]);
                gaps.push(gap);
                details.insert(category.as_str().to_string(), Value::Null);
            }
            for key in ["building", "last_complete"] {
                if let Some(value) = payload.get(key) {
                    category_summary[key] = value.clone();
                }
            }
            if category_summary.get("building").is_some()
                || category_summary.get("last_complete").is_some()
            {
                category_summary["background_reason"] = payload["gaps"][0]["reason"].clone();
            }
            summary.insert(category.as_str().to_string(), category_summary);
            continue;
        }
        if payload.get("unavailable").and_then(Value::as_bool) == Some(true) {
            let category_gaps = incomplete_category_gaps(*category, payload);
            gaps.extend(category_gaps.iter().cloned().map(|mut gap| {
                gap["categories"] = serde_json::json!([category.as_str()]);
                gap
            }));
            summary.insert(
                category.as_str().to_string(),
                serde_json::json!({
                    "status": "unavailable", "unavailable": true, "complete": false, "gaps": category_gaps,
                }),
            );
            for key in ["building", "last_complete"] {
                if let Some(value) = payload.get(key) {
                    summary.get_mut(category.as_str()).unwrap()[key] = value.clone();
                }
            }
            if sections.includes(*category) {
                details.insert(category.as_str().to_string(), Value::Null);
            }
            continue;
        }
        let mut category_summary = summary_for(*category, payload);
        let dead_code_unavailable =
            *category == InspectCategory::DeadCode && dead_code_callgraph_unavailable(payload);
        if dead_code_unavailable {
            let (observation, transient_lock_contention) = dead_code_callgraph_observation(ctx);
            annotate_dead_code_unavailable(
                &mut category_summary,
                payload,
                observation,
                transient_lock_contention,
            );
        }
        if *category == InspectCategory::Duplicates && no_files_matched_scope {
            category_summary["total_analyzed_lines"] = serde_json::json!(0);
            category_summary["duplicated_percent"] = serde_json::json!(0.0);
        }
        if category_is_incomplete(payload)
            || (*category == InspectCategory::Metrics && payload["symbols_complete"] == false)
        {
            category_summary["complete"] = Value::Bool(false);
            let category_gaps = if *category == InspectCategory::Diagnostics {
                coverage_page::attach_diagnostic_coverage_page(
                    payload,
                    &mut category_summary,
                    &mut details,
                    top_k,
                    offset,
                )
            } else {
                None
            }
            .unwrap_or_else(|| incomplete_category_gaps(*category, payload));
            category_summary["gaps"] = Value::Array(category_gaps.clone());
            gaps.extend(category_gaps.into_iter().map(|mut gap| {
                gap["categories"] = serde_json::json!([category.as_str()]);
                gap
            }));
            for key in [
                "parse_errors",
                "skipped_files",
                "skipped_files_count",
                "building",
            ] {
                if let Some(value) = payload.get(key) {
                    category_summary[key] = value.clone();
                }
            }
        }
        if *category == InspectCategory::Diagnostics {
            reply::attach_diagnostics_page(
                payload,
                &mut category_summary,
                &mut details,
                sections.includes(*category),
                top_k,
                offset,
            );
            summary.insert(category.as_str().to_string(), category_summary);
            continue;
        }
        summary.insert(category.as_str().to_string(), category_summary);
        if dead_code_unavailable {
            // No analysis ran, so there is no findings list to show; an empty
            // list would read as "no dead code".
            if sections.includes(*category) {
                details.insert(category.as_str().to_string(), Value::Null);
            }
            continue;
        }
        if sections.includes(*category) {
            if *category == InspectCategory::Metrics {
                details.insert(category.as_str().into(), summary[category.as_str()].clone());
            } else {
                attach_findings_page(&mut details, category.as_str(), payload, top_k, offset);
            }
            if matches!(
                *category,
                InspectCategory::DeadCode | InspectCategory::UnusedExports
            ) {
                let test_only_detail = test_only_details_for(payload, top_k, offset);
                let test_only_total = payload
                    .get("test_only_items")
                    .and_then(Value::as_array)
                    .map_or(0, |a| a.len());
                let test_only_shown = test_only_detail.as_array().map_or(0, |a| a.len());
                if test_only_total > 0 {
                    let key = format!("{}_test_only", category.as_str());
                    details.insert(key.clone(), test_only_detail);
                    crate::list_surfaces::inspect::attach_inspect_page_envelope(
                        &mut details,
                        &key,
                        test_only_shown,
                        test_only_total,
                        offset,
                    );
                }
            }
            if matches!(
                *category,
                InspectCategory::DeadCode
                    | InspectCategory::UnusedExports
                    | InspectCategory::Duplicates
            ) {
                let generated_detail = generated_details_for(payload, top_k, offset);
                let generated_total = payload
                    .get("generated_items")
                    .and_then(Value::as_array)
                    .map_or(0, |a| a.len());
                let generated_shown = generated_detail.as_array().map_or(0, |a| a.len());
                if generated_total > 0 {
                    let key = format!("{}_generated", category.as_str());
                    details.insert(key.clone(), generated_detail);
                    crate::list_surfaces::inspect::attach_inspect_page_envelope(
                        &mut details,
                        &key,
                        generated_shown,
                        generated_total,
                        offset,
                    );
                }
            }
        }
    }

    attach_complexity_size_skips(
        &summary,
        &mut details,
        &snapshot.project_root,
        top_k,
        offset,
    );
    let complete = partial_summary_reason(&summary, sections).is_none() && scope_complete;
    let text = render_inspect_text_with_rows(
        &summary,
        &details,
        scope.map(|(roots, files, completeness)| (roots.len(), files, completeness)),
        sections,
        payloads
            .get(&InspectCategory::Diagnostics)
            .and_then(|payload| payload.get("items"))
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default(),
        top_k,
        offset,
    );
    let scanner_state = saved_scanner_state.cloned().unwrap_or_else(|| {
        let mut state = serde_json::json!({
            "tier2_last_run": tier2_last_run(snapshot, sections.reported_categories(scope.is_some()).copied()),
            "tier2_trigger_reason": ctx.tier2_trigger_reason(),
            "disabled_categories": InspectCategory::disabled()
                .iter()
                .chain(InspectCategory::active().iter().filter(|category| !snapshot.config.inspect.category_enabled(**category)))
                .map(|category| category.as_str())
                .collect::<Vec<_>>(),
        });
        if scope.is_some() && sections.diagnostics_only() {
            state.as_object_mut().unwrap().remove("tier2_last_run");
        }
        state
    });
    let mut payload = serde_json::json!({
        "summary": Value::Object(summary),
        "text": text,
        "complete": complete,
        "scanner_state": scanner_state,
    });
    if let Some(roots) = scope_roots {
        payload["scope_roots"] = Value::Array(
            roots
                .iter()
                .map(|root| Value::String(scope_root_display(&snapshot.project_root, root)))
                .collect(),
        );
        payload["scope_files"] = serde_json::json!(scope_files.unwrap_or(0));
        if no_files_matched_scope {
            payload["no_files_matched_scope"] = Value::Bool(true);
        }
    }
    let pending = payload["summary"]
        .as_object()
        .unwrap()
        .iter()
        .filter(|(_, value)| value["status"] == "pending")
        .map(|(key, _)| key.clone())
        .collect::<Vec<_>>();
    if !pending.is_empty() {
        payload["scanner_state"]["pending_categories"] = serde_json::json!(pending);
    }
    if !details.is_empty() {
        payload["details"] = Value::Object(details);
    }
    if !gaps.is_empty() {
        payload["gaps"] = Value::Array(gaps);
    }
    if let Some(gap) = scope.and_then(|(_, _, completeness)| completeness.gap()) {
        payload["scope_files_complete"] = Value::Bool(false);
        if !payload["gaps"].is_array() {
            payload["gaps"] = serde_json::json!([]);
        }
        payload["gaps"].as_array_mut().unwrap().push(gap);
        set_inspect_completion(payload.as_object_mut().unwrap(), sections);
    }
    payload
}

#[cfg(test)]
fn render_inspect_text(
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    scope: Option<(usize, u64, ScopeCompleteness)>,
    sections: &Sections,
) -> String {
    render_inspect_text_with_rows(
        summary,
        details,
        scope,
        sections,
        details
            .get("diagnostics")
            .and_then(Value::as_array)
            .map(Vec::as_slice)
            .unwrap_or_default(),
        DEFAULT_TOP_K,
        0,
    )
}

/// Render the same agent-facing body for both plugins and the CLI.
fn render_inspect_text_with_rows(
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    scope: Option<(usize, u64, ScopeCompleteness)>,
    sections: &Sections,
    diagnostic_items: &[Value],
    top_k: usize,
    offset: usize,
) -> String {
    let mut lines = Vec::new();
    let available_summary = summary
        .iter()
        .filter(|(_, value)| {
            value["unavailable"] != true
                && value["not_computed"] != true
                && value["off"] != true
                && value["status"] != "not_requested"
                && value["status"] != "pending"
                && value["callgraph_available"] != false
        })
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect::<Map<String, Value>>();
    let default_rows = sections
        .detail_categories
        .is_empty()
        .then_some(diagnostic_items);
    reply::render_diagnostics_category(&mut lines, &available_summary, details, default_rows);
    if let Some((root_count, file_count, completeness)) = scope {
        let root_label = if root_count == 1 { "root" } else { "roots" };
        let file_label = if file_count == 1 { "file" } else { "files" };
        let suffix = completeness.count_suffix(file_count);
        let qualifier = if completeness.is_complete() {
            ""
        } else {
            "at least "
        };
        lines.push(format!(
            "scope: {root_count} {root_label}, {qualifier}{file_count} {file_label}{suffix}"
        ));
    }
    render_scoped_diagnostics_coverage(&mut lines, &available_summary);
    if !lines.is_empty() {
        lines.push(String::new());
    }
    let zero_scope =
        scope.is_some_and(|(_, files, completeness)| files == 0 && completeness.is_complete());
    render_findings(&mut lines, &available_summary, details, zero_scope);
    for (name, value) in summary {
        let Some((age, payload)) = text_gaps::older_result(value) else {
            continue;
        };
        let Ok(category) = name.parse::<InspectCategory>() else {
            continue;
        };
        if value["not_computed"] == true
            && !sections.detail_categories.is_empty()
            && !sections.includes(category)
        {
            continue;
        }
        lines.push(format!("{}: result from {age} ago", text_gaps::label(name)));
        let older_summary = Map::from_iter([(name.clone(), summary_for(category, payload))]);
        let mut older_details = Map::new();
        if sections.includes(category) || category == InspectCategory::Cycles {
            attach_findings_page(&mut older_details, name, payload, top_k, offset);
        }
        render_findings(&mut lines, &older_summary, &older_details, zero_scope);
    }
    if available_summary
        .values()
        .any(|value| value["excluded_test_count"].as_u64().unwrap_or_default() > 0)
    {
        lines.push("Test and fixture files are left out of these counts; pass includeTests to include them.".into());
    }
    let mut text = text_gaps::render(lines, text_gaps::collect(summary, sections));
    if sections.includes(InspectCategory::Diagnostics) {
        let mut paths = Vec::new();
        if let Some(diagnostics) = summary.get("diagnostics") {
            render_uncovered_file_groups(&mut paths, "diagnostics", diagnostics, details);
        }
        if !paths.is_empty() {
            text.push('\n');
            text.push_str(&paths.join("\n"));
        }
    }
    if sections.includes(InspectCategory::Complexity) {
        let mut paths = Vec::new();
        render_complexity_skipped_files(&mut paths, details);
        if !paths.is_empty() {
            if !text.contains("\nNot checked:\n") {
                text.push_str("\n\nNot checked:");
            }
            text.push('\n');
            text.push_str(&paths.join("\n"));
        }
    }
    text
}

pub(super) fn render_findings(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    show_zero_denominator: bool,
) {
    render_duplicates_category(
        lines,
        "Duplicates",
        summary,
        details,
        "duplicates",
        show_zero_denominator,
    );
    render_complexity_category(lines, summary, details);
    render_cycles_category(lines, summary, details);
    render_symbol_category(lines, "Dead code", summary, details, "dead_code");
    render_symbol_category(lines, "Unused exports", summary, details, "unused_exports");
    render_todos(lines, summary, details);
}

/// Say how many scoped files a blocking scoped inspect obtained authoritative
/// diagnostics for, and how many it left out because of the file cap. The
/// count is of files with authoritative diagnostics, not of files handed to a
/// server: a file a server was asked about but never certified (its workspace
/// failed to load, say) is a gap, and counting it here would read as success
/// next to the gap line.
fn render_scoped_diagnostics_coverage(lines: &mut Vec<String>, summary: &Map<String, Value>) {
    if summary
        .get("diagnostics")
        .is_some_and(|section| section["complete"] == false)
    {
        return;
    }
    let Some(coverage) = summary
        .get("diagnostics")
        .and_then(|section| section.get("coverage"))
    else {
        return;
    };
    let files = coverage.get("files").and_then(Value::as_u64).unwrap_or(0);
    if files == 0 {
        return;
    }
    let authoritative = coverage
        .get("authoritative")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let not_examined = coverage
        .get("not_examined")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let noun = if files == 1 { "file" } else { "files" };
    let mut line = format!("Diagnostics: checked {authoritative} of {files} scoped {noun}");
    if not_examined > 0 {
        let cap = coverage
            .get("file_cap")
            .and_then(Value::as_u64)
            .unwrap_or(0);
        line.push_str(&format!(
            " ({not_examined} not examined: at most {cap} files per scoped inspect; narrow the scope)"
        ));
    }
    lines.push(line);
}

/// List at most `topK` affected paths, without repeating the header's causes
/// and file counts. The structured gaps use the same page.
fn render_uncovered_file_groups(
    lines: &mut Vec<String>,
    category: &str,
    section: &Value,
    details: &Map<String, Value>,
) {
    if section
        .get("uncovered_file_groups")
        .and_then(Value::as_array)
        .filter(|groups| !groups.is_empty())
        .is_none()
    {
        return;
    }
    // The gap lines above already explain the causes and file counts.
    let list_key = format!("{category}_uncovered_files");
    lines.push("Affected files:".to_string());
    for file in details
        .get(&list_key)
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
    {
        lines.push(format!("  {file}"));
    }
    if let Some(trailer) = crate::list_surfaces::inspect::trailer_from_details(details, &list_key) {
        lines.push(trailer);
    }
}

fn render_complexity_category(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
) {
    let Some(section) = summary.get("complexity") else {
        return;
    };
    let count = section.get("count").and_then(Value::as_u64).unwrap_or(0);
    let cutoff = if let Some(thresholds) = section["thresholds"].as_array() {
        let thresholds = thresholds.iter().map(Value::to_string).collect::<Vec<_>>();
        format!(
            "counted using different cutoffs ({})",
            text_gaps::joined(&thresholds, "and")
        )
    } else {
        let threshold = section["threshold"].as_u64().unwrap_or(10);
        format!("at {threshold} or more")
    };
    if count == 0 {
        lines.push(format!("Complexity: 0 functions {cutoff}."));
        return;
    }
    let worst = section.get("worst").and_then(Value::as_object);
    let worst_text = worst.map_or_else(String::new, |item| {
        let file = item.get("file").and_then(Value::as_str).unwrap_or("?");
        let function = item.get("function").and_then(Value::as_str).unwrap_or("?");
        let complexity = item.get("complexity").and_then(Value::as_u64).unwrap_or(0);
        format!(" (worst: {file}::{function}, {complexity})")
    });
    lines.push(format!(
        "Complexity: {count} functions {cutoff}{worst_text}."
    ));
    let Some(items) = details.get("complexity").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        let file = item.get("file").and_then(Value::as_str).unwrap_or("?");
        let function = item.get("function").and_then(Value::as_str).unwrap_or("?");
        let line = item.get("line").and_then(Value::as_u64).unwrap_or(0);
        let complexity = item.get("complexity").and_then(Value::as_u64).unwrap_or(0);
        lines.push(format!("  {file}:{line} {function} ({complexity})"));
    }
    if let Some(trailer) =
        crate::list_surfaces::inspect::trailer_from_details(details, "complexity")
    {
        lines.push(trailer);
    }
}

fn render_cycles_category(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
) {
    if !details.contains_key("cycles") {
        return;
    }
    let Some(section) = summary.get("cycles") else {
        return;
    };
    if let Some(status) = section.get("status").and_then(Value::as_str) {
        lines.push(format!("Import cycles: {status}"));
        return;
    }
    let count = section.get("count").and_then(Value::as_u64).unwrap_or(0);
    let coverage = js_ts_coverage_suffix(section);
    if count == 0 {
        lines.push(format!("Import cycles: 0{coverage}"));
        return;
    }
    let largest = section.get("largest").and_then(Value::as_u64).unwrap_or(0);
    let cycle_word = if count == 1 { "cycle" } else { "cycles" };
    let file_word = if largest == 1 { "file" } else { "files" };
    if section["scope_relation"] == "touches" {
        lines.push(format!("Import cycles: {count} {cycle_word} touch the scope (largest: {largest} scoped {file_word}){coverage}"));
    } else {
        lines.push(format!(
            "Import cycles: {count} import {cycle_word} (largest: {largest} {file_word}){coverage}"
        ));
    }
    let Some(items) = details.get("cycles").and_then(Value::as_array) else {
        return;
    };
    for item in items {
        let cycle = item.get("cycle").and_then(Value::as_str).unwrap_or("?");
        let edge_kind = item
            .get("edge_kind")
            .and_then(Value::as_str)
            .unwrap_or("unknown");
        lines.push(format!("  {cycle} [{edge_kind}]"));
        if let Some(edges) = item.get("edges").and_then(Value::as_array) {
            for edge in edges {
                let from = edge.get("from").and_then(Value::as_str).unwrap_or("?");
                let to = edge.get("to").and_then(Value::as_str).unwrap_or("?");
                let imports = edge
                    .get("imports")
                    .and_then(Value::as_array)
                    .map(|imports| {
                        imports
                            .iter()
                            .map(render_cycle_import)
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                    .unwrap_or_default();
                if imports.is_empty() {
                    lines.push(format!("    {from} -> {to}"));
                } else {
                    lines.push(format!("    {from} -> {to} via {imports}"));
                }
            }
        }
    }
    if let Some(trailer) = crate::list_surfaces::inspect::trailer_from_details(details, "cycles") {
        lines.push(trailer);
    }
}

fn render_cycle_import(import: &Value) -> String {
    let specifier = import
        .get("specifier")
        .and_then(Value::as_str)
        .unwrap_or("?");
    let kind = import
        .get("kind")
        .and_then(Value::as_str)
        .unwrap_or("import");
    let line = import.get("line").and_then(Value::as_u64).unwrap_or(0);
    if line == 0 {
        format!("{kind} '{specifier}'")
    } else {
        format!("{kind} '{specifier}' line {line}")
    }
}

fn js_ts_coverage_suffix(section: &Value) -> &'static str {
    if section["includes_other_source_languages"] == true {
        " (JavaScript and TypeScript only)"
    } else {
        ""
    }
}

/// Pick the fuller drill-down list when present (sections requested), else the
/// summary's ranked `top` preview.
fn category_items<'a>(
    summary: &'a Map<String, Value>,
    details: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a Vec<Value>> {
    if let Some(items) = details.get(key).and_then(Value::as_array) {
        return Some(items);
    }
    summary
        .get(key)
        .and_then(|s| s.get("top"))
        .and_then(Value::as_array)
}

/// Categories whose findings are `{file, symbol}` (dead_code, unused_exports).
fn render_symbol_category(
    lines: &mut Vec<String>,
    label: &str,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    key: &str,
) {
    let Some(section) = summary.get(key) else {
        return;
    };
    if section["callgraph_available"] == false
        || section["status"].is_string()
        || section["count"].is_null()
    {
        return;
    }
    let count = section.get("count").and_then(Value::as_u64).unwrap_or(0);
    let suffix = dead_code_language_suffix(section);
    let generated_suffix = generated_count_suffix(section);
    let excluded = excluded_test_clause(section);
    let coverage = js_ts_coverage_suffix(section);
    if count == 0 {
        lines.push(format!("{label}: 0{generated_suffix}{excluded}{coverage}"));
    } else {
        let tail = if coverage.is_empty() { ":" } else { coverage };
        lines.push(format!(
            "{label}: {count}{suffix}{generated_suffix}{excluded}{tail}"
        ));
        if let Some(items) = category_items(summary, details, key) {
            for item in items.iter().filter(|item| !item_is_generated(item)) {
                let file = item.get("file").and_then(Value::as_str).unwrap_or("?");
                let symbol = item.get("symbol").and_then(Value::as_str).unwrap_or("?");
                lines.push(format!("  {file}::{symbol}"));
            }
        }
        if let Some(trailer) = crate::list_surfaces::inspect::trailer_from_details(details, key) {
            lines.push(trailer);
        }
    }
    render_generated_symbol_usage(lines, summary, details, key);
    render_test_only_usage(lines, summary, details, key);
    if section["parse_errors"].as_array().is_some_and(|errors| {
        errors.iter().any(|error| {
            error["message"]
                .as_str()
                .is_some_and(|message| message.starts_with("parse:"))
        })
    }) {
        lines.push(
            "A symbol used only from files that could not be parsed may appear in this list."
                .to_string(),
        );
    }
}

/// The headline clause for findings a category withheld because they live in
/// test trees or fixtures (`excluded_test_count` in `excluded_test_files`
/// files). Empty when nothing was withheld, so product-only counts never hide
/// that more exists.
fn excluded_test_clause(section: &Value) -> String {
    let count = section
        .get("excluded_test_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if count == 0 {
        return String::new();
    }
    let files = section
        .get("excluded_test_files")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let file_label = if files == 1 { "file" } else { "files" };
    format!(
        " · excluded {} in {} test/fixture {file_label} (pass includeTests to see them)",
        crate::inspect::thousands(count),
        crate::inspect::thousands(files)
    )
}

fn generated_count_suffix(section: &Value) -> String {
    let generated_count = section
        .get("generated_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if generated_count == 0 {
        String::new()
    } else {
        format!(" (generated: {generated_count})")
    }
}

fn item_is_generated(item: &Value) -> bool {
    item.get("generated").and_then(Value::as_bool) == Some(true)
}

fn render_generated_symbol_usage(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    key: &str,
) {
    let generated_count = summary
        .get(key)
        .and_then(|section| section.get("generated_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if generated_count == 0 {
        return;
    }
    lines.push(format!("  generated: {generated_count}:"));
    if let Some(items) = generated_items(summary, details, key) {
        for item in items {
            let file = item.get("file").and_then(Value::as_str).unwrap_or("?");
            let symbol = item.get("symbol").and_then(Value::as_str).unwrap_or("?");
            lines.push(format!("    {file}::{symbol}"));
        }
    }
    if let Some(trailer) =
        crate::list_surfaces::inspect::trailer_from_details(details, &format!("{key}_generated"))
    {
        lines.push(trailer);
    }
}

fn render_test_only_usage(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    key: &str,
) {
    let test_only_count = summary
        .get(key)
        .and_then(|section| section.get("test_only_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if test_only_count == 0 {
        return;
    }
    lines.push(format!("  test-only usage: {test_only_count}:"));
    if let Some(items) = test_only_items(summary, details, key) {
        for item in items {
            let file = item.get("file").and_then(Value::as_str).unwrap_or("?");
            let symbol = item.get("symbol").and_then(Value::as_str).unwrap_or("?");
            let used_by = format_used_by_tests(item.get("used_by"));
            lines.push(format!("    {file}::{symbol} — used by {used_by}"));
        }
    }
    if let Some(trailer) =
        crate::list_surfaces::inspect::trailer_from_details(details, &format!("{key}_test_only"))
    {
        lines.push(trailer);
    }
}

fn test_only_items<'a>(
    summary: &'a Map<String, Value>,
    details: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a Vec<Value>> {
    let detail_key = format!("{key}_test_only");
    if let Some(items) = details.get(&detail_key).and_then(Value::as_array) {
        return Some(items);
    }
    summary
        .get(key)
        .and_then(|s| s.get("test_only_top"))
        .and_then(Value::as_array)
}

fn generated_items<'a>(
    summary: &'a Map<String, Value>,
    details: &'a Map<String, Value>,
    key: &str,
) -> Option<&'a Vec<Value>> {
    let detail_key = format!("{key}_generated");
    if let Some(items) = details.get(&detail_key).and_then(Value::as_array) {
        return Some(items);
    }
    summary
        .get(key)
        .and_then(|s| s.get("generated_top"))
        .and_then(Value::as_array)
}

fn format_used_by_tests(value: Option<&Value>) -> String {
    let names = value
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    if names.is_empty() {
        "test file".to_string()
    } else {
        names.join(", ")
    }
}

/// `(rust 214, ts 143)` language breakdown for dead_code; empty for others.
fn dead_code_language_suffix(section: &Value) -> String {
    let Some(by_lang) = section.get("by_language").and_then(Value::as_object) else {
        return String::new();
    };
    if by_lang.is_empty() {
        return String::new();
    }
    let mut pairs: Vec<(&String, u64)> = by_lang
        .iter()
        .map(|(k, v)| (k, v.as_u64().unwrap_or(0)))
        .collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let rendered = pairs
        .iter()
        .map(|(lang, n)| format!("{} {n}", text_gaps::diagnostic_language(lang)))
        .collect::<Vec<_>>()
        .join(", ");
    format!(" ({rendered})")
}

fn render_duplicates_category(
    lines: &mut Vec<String>,
    label: &str,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    key: &str,
    show_zero_denominator: bool,
) {
    let Some(section) = summary.get(key) else {
        return;
    };
    if let Some(status) = section.get("status").and_then(Value::as_str) {
        lines.push(format!("{label}: {status}"));
        return;
    }

    let count = section.get("count").and_then(Value::as_u64).unwrap_or(0);
    let generated_count = section
        .get("generated_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let generated_suffix = if generated_count == 0 {
        String::new()
    } else {
        format!(" (generated: {generated_count})")
    };
    let excluded = excluded_test_clause(section);
    if section["scope_relation"] == "touches" && !show_zero_denominator {
        lines.push(format!(
            "{label}: {count} groups touch the scope{generated_suffix}"
        ));
        if count > 0 {
            render_duplicate_rows(lines, summary, details, key);
        }
        if let Some(trailer) = crate::list_surfaces::inspect::trailer_from_details(details, key) {
            lines.push(trailer);
        }
        render_generated_duplicate_usage(lines, summary, details, key);
        return;
    }
    let Some(duplicated_lines) = section.get("duplicated_lines").and_then(Value::as_u64) else {
        if count == 0 {
            lines.push(format!("{label}: 0{generated_suffix}{excluded}"));
            render_generated_duplicate_usage(lines, summary, details, key);
            return;
        }
        lines.push(format!(
            "{label}: {count}{}{generated_suffix}{excluded} (top by cost):",
            duplicate_suppression_clause(section)
        ));
        render_duplicate_rows(lines, summary, details, key);
        if let Some(trailer) = crate::list_surfaces::inspect::trailer_from_details(details, key) {
            lines.push(trailer);
        }
        render_generated_duplicate_usage(lines, summary, details, key);
        return;
    };

    let total_lines = section
        .get("total_analyzed_lines")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let percent = section
        .get("duplicated_percent")
        .and_then(Value::as_f64)
        .unwrap_or_else(|| duplicate_percent(duplicated_lines, total_lines));
    let file_count = section
        .get("duplicated_file_count")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let group_count = count;
    let suppression_clause = duplicate_suppression_clause(section);
    let suffix = if count > 0 { " (top by cost):" } else { "" };
    // Old cached contributions can lack line counts. Suppress their unknown
    // denominator, but print an explicit zero when a resolved scope contains
    // no files in the inspect corpus.
    let percent_clause = if total_lines > 0 || show_zero_denominator {
        format!(
            " ({}% of {total_lines} analyzed lines)",
            format_percent(percent)
        )
    } else {
        String::new()
    };
    lines.push(format!(
        "{label}: {duplicated_lines} duplicated lines{percent_clause} across {file_count} files, {group_count} {}{suppression_clause}{generated_suffix}{excluded}{suffix}",
        plural_group(group_count),
    ));
    if count > 0 {
        render_duplicate_rows(lines, summary, details, key);
    }
    if let Some(trailer) = crate::list_surfaces::inspect::trailer_from_details(details, key) {
        lines.push(trailer);
    }
    render_generated_duplicate_usage(lines, summary, details, key);
}

fn render_duplicate_rows(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    key: &str,
) {
    if let Some(items) = category_items(summary, details, key) {
        for item in items.iter().filter(|item| !item_is_generated(item)) {
            let cost = item.get("cost").and_then(Value::as_u64).unwrap_or(0);
            let files: Vec<&str> = item
                .get("files")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            lines.push(format!("  {cost}  {}", files.join(" == ")));
            if duplicate_group_file_count(&files) >= 3 {
                lines
                    .push("      suggestion: consider extracting into a shared module".to_string());
            }
        }
    }
}

fn render_generated_duplicate_usage(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
    key: &str,
) {
    let generated_count = summary
        .get(key)
        .and_then(|section| section.get("generated_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0);
    if generated_count == 0 {
        return;
    }
    lines.push(format!("  generated: {generated_count}:"));
    if let Some(items) = generated_items(summary, details, key) {
        for item in items {
            let cost = item.get("cost").and_then(Value::as_u64).unwrap_or(0);
            let files: Vec<&str> = item
                .get("files")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default();
            lines.push(format!("    {cost}  {}", files.join(" == ")));
        }
    }
    if let Some(trailer) =
        crate::list_surfaces::inspect::trailer_from_details(details, &format!("{key}_generated"))
    {
        lines.push(trailer);
    }
}

fn duplicate_suppression_clause(section: &Value) -> String {
    let mirror = section
        .get("mirror_suppressed_groups")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let marker = section
        .get("marker_suppressed_groups")
        .and_then(Value::as_u64)
        .unwrap_or(0);
    let expected = mirror + marker;
    if expected == 0 {
        String::new()
    } else {
        format!(
            "; {} expected copies not counted",
            crate::inspect::thousands(expected)
        )
    }
}

fn plural_group(count: u64) -> &'static str {
    if count == 1 {
        "group"
    } else {
        "groups"
    }
}

fn duplicate_group_file_count(files: &[&str]) -> usize {
    files
        .iter()
        .map(|file| display_file_from_duplicate_occurrence(file))
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

fn display_file_from_duplicate_occurrence(value: &str) -> &str {
    let Some((file, range)) = value.rsplit_once(':') else {
        return value;
    };
    let Some((start, end)) = range.split_once('-') else {
        return value;
    };
    if start.chars().all(|char| char.is_ascii_digit())
        && end.chars().all(|char| char.is_ascii_digit())
    {
        file
    } else {
        value
    }
}

fn duplicate_percent(duplicated_lines: u64, total_lines: u64) -> f64 {
    if total_lines == 0 {
        0.0
    } else {
        (duplicated_lines as f64 * 100.0) / total_lines as f64
    }
}

fn format_percent(percent: f64) -> String {
    format!("{percent:.1}")
}

fn render_todos(
    lines: &mut Vec<String>,
    summary: &Map<String, Value>,
    details: &Map<String, Value>,
) {
    let Some(section) = summary.get("todos") else {
        return;
    };
    let count = section.get("count").and_then(Value::as_u64).unwrap_or(0);
    let excluded = excluded_test_clause(section);
    if count == 0 {
        // Zero product TODOs prints nothing, unless some were withheld.
        if !excluded.is_empty() {
            lines.push(format!("TODOs: 0{excluded}"));
        }
        return;
    }
    let by_kind = section
        .get("by_kind")
        .and_then(Value::as_object)
        .map(|map| {
            let mut pairs: Vec<(&String, u64)> = map
                .iter()
                .map(|(k, v)| (k, v.as_u64().unwrap_or(0)))
                .collect();
            pairs.sort_by(|a, b| a.0.cmp(b.0));
            pairs
                .iter()
                .map(|(kind, n)| format!("{kind} {n}"))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .unwrap_or_default();
    if by_kind.is_empty() {
        lines.push(format!("TODOs: {count}{excluded}"));
    } else {
        lines.push(format!("TODOs: {count} ({by_kind}){excluded}"));
    }
    // Detail rows only when explicitly drilled into (sections: ["todos"]) — the
    // scanner populates details["todos"] only then, keeping the default summary
    // compact while honoring an explicit request for the items.
    if let Some(items) = details.get("todos").and_then(Value::as_array) {
        for item in items {
            let file = item.get("file").and_then(Value::as_str).unwrap_or("?");
            let line = item.get("line").and_then(Value::as_u64).unwrap_or(0);
            let marker = item.get("marker").and_then(Value::as_str).unwrap_or("?");
            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
            lines.push(format!("  {file}:{line} {marker} {text}"));
        }
    }
    if let Some(trailer) = crate::list_surfaces::inspect::trailer_from_details(details, "todos") {
        lines.push(trailer);
    }
}

/// True when the dead-code aggregate could not run because the callgraph was
/// not usable.
fn dead_code_callgraph_unavailable(payload: &Value) -> bool {
    payload.get("callgraph_available").and_then(Value::as_bool) == Some(false)
}

/// Mark an unavailable dead-code summary with the analysis code, the callgraph
/// index status and cause, and null findings, so it can never read as zero
/// findings. Other analyses in the same inspect response are unaffected.
///
/// `observation` is the callgraph plane's current state. When the plane now
/// reports ready but this aggregate was computed without a usable graph, the
/// analysis is still unavailable; its cause comes from the aggregate.
fn annotate_dead_code_unavailable(
    summary: &mut Value,
    payload: &Value,
    observation: crate::feature_status::IndexObservation,
    transient_lock_contention: bool,
) {
    use crate::feature_status::{cause, IndexEffective, IndexObservation};
    let observation = if observation.is_ready() {
        IndexObservation::unavailable(
            payload
                .get("callgraph_unavailable_reason")
                .and_then(Value::as_str)
                .unwrap_or(cause::RUNTIME_NOT_OBSERVED),
        )
    } else {
        observation
    };
    let building = transient_lock_contention;
    let code = match observation.effective {
        IndexEffective::Off => "callgraph_off",
        IndexEffective::Building => "callgraph_building",
        IndexEffective::Ready | IndexEffective::Unavailable => "callgraph_unavailable",
    };
    summary["status"] = serde_json::json!(if building { "pending" } else { "unavailable" });
    summary["code"] = serde_json::json!(code);
    summary["index"] = observation.consumer_json();
    summary["findings"] = Value::Null;
    if building {
        summary["building"] = serde_json::json!({ "state": "building" });
    }
}

#[cfg(test)]
pub(crate) fn summary_for_test(category: InspectCategory, payload: &Value) -> Value {
    summary_for(category, payload)
}

#[cfg(test)]
pub(crate) fn annotate_dead_code_unavailable_for_test(
    summary: &mut Value,
    payload: &Value,
    observation: crate::feature_status::IndexObservation,
) {
    annotate_dead_code_unavailable(summary, payload, observation, false);
}

pub(super) fn summary_for(category: InspectCategory, payload: &Value) -> Value {
    computed_summary_for(category, payload)
}

fn computed_summary_for(category: InspectCategory, payload: &Value) -> Value {
    let mut summary = match category {
        InspectCategory::Diagnostics => diagnostics_summary_for(payload),
        InspectCategory::Metrics => reply::metrics_summary_for(payload),
        InspectCategory::Todos => serde_json::json!({
            "count": count_from_payload(Some(payload)),
            "by_kind": payload.get("by_kind").or_else(|| payload.get("by_marker")).cloned().unwrap_or_else(|| serde_json::json!({})),
        }),
        InspectCategory::DeadCode
            if payload.get("callgraph_available").and_then(Value::as_bool) == Some(false) =>
        {
            // No dead-code analysis ran without the graph. Report the capability
            // failure without inventing a zero or claiming a complete result.
            serde_json::json!({
                "callgraph_available": false,
                "reason": payload.get("callgraph_unavailable_reason"),
            })
        }
        InspectCategory::DeadCode => serde_json::json!({
            "count": payload.get("count").cloned().unwrap_or_else(|| serde_json::json!(0)),
            "supported_language_files": payload.get("supported_language_files"),
            "generated_count": generated_count_from_payload(Some(payload)),
            "total_count": total_count_from_payload(Some(payload)),
            "test_only_count": test_only_count_from_payload(Some(payload)),
            "by_language": payload.get("by_language").cloned().unwrap_or_else(|| serde_json::json!({})),
            "languages_skipped": payload.get("languages_skipped").cloned().unwrap_or_else(|| serde_json::json!([])),
            "top": top_preview_from_payload(Some(payload)),
            "generated_top": generated_top_from_payload(Some(payload)),
            "test_only_top": test_only_top_from_payload(Some(payload)),
        }),
        InspectCategory::UnusedExports => serde_json::json!({
            "count": count_from_payload(Some(payload)),
            "generated_count": generated_count_from_payload(Some(payload)),
            "total_count": total_count_from_payload(Some(payload)),
            "test_only_count": test_only_count_from_payload(Some(payload)),
            "top": top_preview_from_payload(Some(payload)),
            "generated_top": generated_top_from_payload(Some(payload)),
            "test_only_top": test_only_top_from_payload(Some(payload)),
        }),
        InspectCategory::Duplicates => {
            let mut section = Map::new();
            section.insert(
                "count".to_string(),
                serde_json::json!(count_from_payload(Some(payload))),
            );
            section.insert(
                "total_groups".to_string(),
                serde_json::json!(payload
                    .get("total_groups")
                    .or_else(|| payload.get("groups_count"))
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| count_from_payload(Some(payload)))),
            );
            for key in [
                "scope_relation",
                "generated_count",
                "total_count",
                "duplicated_lines",
                "duplicated_percent",
                "duplicated_file_count",
                "generated_duplicated_lines",
                "generated_duplicated_file_count",
                "total_duplicated_lines",
                "total_duplicated_file_count",
                "total_analyzed_lines",
                "suppressed_groups",
                "mirror_suppressed_groups",
                "marker_suppressed_groups",
            ] {
                if let Some(value) = payload.get(key).cloned() {
                    section.insert(key.to_string(), value);
                }
            }
            section.insert("top".to_string(), top_preview_from_payload(Some(payload)));
            section.insert(
                "generated_top".to_string(),
                generated_top_from_payload(Some(payload)),
            );
            Value::Object(section)
        }
        InspectCategory::Cycles => serde_json::json!({
            "count": count_from_payload(Some(payload)),
            "largest": payload.get("largest").and_then(Value::as_u64).unwrap_or(0),
        }),
        InspectCategory::Complexity => serde_json::json!({
            "count": count_from_payload(Some(payload)),
            "threshold": payload.get("threshold").and_then(Value::as_u64).unwrap_or(10),
            "worst": payload.get("worst").cloned().unwrap_or(Value::Null),
        }),
        _ => serde_json::json!({ "count": count_from_payload(Some(payload)) }),
    };
    if category == InspectCategory::Cycles {
        if let Some(relation) = payload.get("scope_relation") {
            summary["scope_relation"] = relation.clone();
        }
    }
    if matches!(
        category,
        InspectCategory::Cycles | InspectCategory::UnusedExports
    ) && payload["includes_other_source_languages"] == true
    {
        summary["includes_other_source_languages"] = Value::Bool(true);
    }
    // Findings withheld from `count` because they live in test files or
    // fixtures; carried through so a reader can see what was left out.
    if matches!(
        category,
        InspectCategory::Todos
            | InspectCategory::DeadCode
            | InspectCategory::UnusedExports
            | InspectCategory::Duplicates
    ) && summary.is_object()
    {
        for key in ["excluded_test_count", "excluded_test_files"] {
            if let Some(value) = payload.get(key) {
                summary[key] = value.clone();
            }
        }
    }
    summary
}

fn diagnostics_summary_for(payload: &Value) -> Value {
    let mut summary = serde_json::json!({
        "errors": payload.get("errors"),
        "warnings": payload.get("warnings"),
        "info": payload.get("info"),
        "hints": payload.get("hints"),
    });
    if let Some(by_producer) = payload.get("by_producer") {
        summary["by_producer"] = by_producer.clone();
    }
    if let Some(notes) = payload.get("notes") {
        summary["notes"] = notes.clone();
    }
    if let Some(not_applicable) = payload.get("not_applicable") {
        summary["not_applicable"] = not_applicable.clone();
    }
    if let Some(coverage) = payload.get("coverage") {
        summary["coverage"] = coverage.clone();
    }
    summary
}

fn attach_findings_page(
    details: &mut Map<String, Value>,
    key: &str,
    payload: &Value,
    top_k: usize,
    offset: usize,
) {
    let items = payload
        .get("items")
        .or_else(|| payload.get("groups"))
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice);
    let page = items
        .iter()
        .skip(offset)
        .take(top_k)
        .cloned()
        .collect::<Vec<_>>();
    let shown = page.len();
    details.insert(key.into(), Value::Array(page));
    crate::list_surfaces::inspect::attach_inspect_page_envelope(
        details,
        key,
        shown,
        items.len(),
        offset,
    );
}

fn test_only_details_for(payload: &Value, top_k: usize, offset: usize) -> Value {
    match payload.get("test_only_items").and_then(Value::as_array) {
        Some(items) => Value::Array(items.iter().skip(offset).take(top_k).cloned().collect()),
        None => serde_json::json!([]),
    }
}

fn generated_details_for(payload: &Value, top_k: usize, offset: usize) -> Value {
    match payload.get("generated_items").and_then(Value::as_array) {
        Some(items) => Value::Array(items.iter().skip(offset).take(top_k).cloned().collect()),
        None => serde_json::json!([]),
    }
}

/// Parse failures leave real findings in the successfully parsed files. Read
/// failures and unavailable producers still cannot supply a current count.
fn partial_parse_findings_available(category: InspectCategory, payload: &Value) -> bool {
    matches!(
        category,
        InspectCategory::DeadCode | InspectCategory::UnusedExports
    ) && payload["unavailable"] != true
        && payload["callgraph_available"] != false
        && payload["parse_errors"].as_array().is_some_and(|errors| {
            !errors.is_empty()
                && errors.iter().all(|error| {
                    error["message"]
                        .as_str()
                        .is_some_and(|message| message.starts_with("parse:"))
                })
        })
        && payload["skipped_files"]
            .as_array()
            .is_none_or(Vec::is_empty)
        && payload["skipped_files_count"]
            .as_u64()
            .is_none_or(|count| count == 0)
        && payload["gaps"]
            .as_array()
            .is_none_or(|gaps| gaps.iter().all(|gap| gap["kind"] == "language_unsupported"))
}

fn available_count_from_payload(category: InspectCategory, payload: &Value) -> Option<usize> {
    let incomplete_files = ["parse_errors", "skipped_files"].iter().any(|key| {
        payload[*key]
            .as_array()
            .is_some_and(|files| !files.is_empty())
    }) || payload["skipped_files_count"]
        .as_u64()
        .is_some_and(|count| count > 0);
    if category_is_incomplete(payload)
        && !partial_parse_findings_available(category, payload)
        && (incomplete_files
            || payload["gaps"]
                .as_array()
                .is_none_or(|gaps| gaps.iter().any(|gap| gap["kind"] != "language_unsupported")))
    {
        return None;
    }
    payload
        .get("count")
        .and_then(Value::as_u64)
        .map(|count| count as usize)
}

fn count_from_payload(payload: Option<&Value>) -> u64 {
    payload
        .and_then(|payload| payload.get("count"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// Pass through the scanner's already-ranked `top` preview (highest-signal
/// findings) into the summary view. Omitted (empty array) when absent so the
/// summary stays compact for empty/legacy payloads.
fn top_preview_from_payload(payload: Option<&Value>) -> Value {
    payload
        .and_then(|payload| payload.get("top"))
        .filter(|top| top.is_array())
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]))
}

fn test_only_count_from_payload(payload: Option<&Value>) -> u64 {
    payload
        .and_then(|payload| payload.get("test_only_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn generated_count_from_payload(payload: Option<&Value>) -> u64 {
    payload
        .and_then(|payload| payload.get("generated_count"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

fn total_count_from_payload(payload: Option<&Value>) -> u64 {
    payload
        .and_then(|payload| payload.get("total_count"))
        .and_then(Value::as_u64)
        .unwrap_or_else(|| {
            count_from_payload(payload)
                + test_only_count_from_payload(payload)
                + generated_count_from_payload(payload)
        })
}

fn test_only_top_from_payload(payload: Option<&Value>) -> Value {
    payload
        .and_then(|payload| payload.get("test_only_top"))
        .filter(|top| top.is_array())
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]))
}

fn generated_top_from_payload(payload: Option<&Value>) -> Value {
    payload
        .and_then(|payload| payload.get("generated_top"))
        .filter(|top| top.is_array())
        .cloned()
        .unwrap_or_else(|| serde_json::json!([]))
}

fn tier2_last_run(
    snapshot: &InspectSnapshot,
    categories: impl Iterator<Item = InspectCategory>,
) -> Option<i64> {
    let mut tier2 = categories.filter(|category| category.is_tier2()).peekable();
    tier2.peek()?;
    let cache =
        InspectCache::open_readonly(snapshot.inspect_dir.clone(), snapshot.project_root.clone())
            .ok()
            .flatten()?;
    tier2
        .filter_map(|category| cache.last_full_run(category).ok().flatten())
        .max()
}

fn empty_string(value: &Value) -> bool {
    value.as_str().is_some_and(|value| value.trim().is_empty())
}

fn empty_array(value: &Value) -> bool {
    value.as_array().is_some_and(|value| value.is_empty())
}

fn invalid_request(id: &str, message: String) -> Response {
    Response::error(id, "invalid_request", message)
}

#[cfg(test)]
mod lsp_applicability_failure_tests {
    use super::*;

    #[test]
    fn entry_limit_preserves_incomplete_failure_response() {
        let root = PathBuf::from("workspace");
        let old_error = ApplicabilityResolutionError::RootUnreadable {
            root: root.clone(),
            reason: "applicability walk incomplete: entry limit 3 reached".into(),
        };
        let error = ApplicabilityResolutionError::EntryLimitReached { root, entries: 3 };
        assert_eq!(
            applicability_failure_reason(&error),
            applicability_failure_reason(&old_error)
        );
        assert_eq!(
            applicability_failure_detail(error),
            applicability_failure_detail(old_error)
        );
    }
}

#[cfg(test)]
mod runtime_note_tests {
    use super::*;

    fn context() -> AppContext {
        crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        )
    }

    #[test]
    fn scoped_runtime_notes_skip_discovery_without_notes() {
        assert!(scoped_runtime_notes(&context(), || panic!("unneeded scope discovery")).is_empty());
        #[cfg(unix)]
        {
            let (_dir, ctx, _) = context_with_client(None);
            assert!(scoped_runtime_notes(&ctx, || panic!("clients have no notes")).is_empty());
        }
    }

    #[cfg(unix)]
    fn context_with_client(note: Option<&str>) -> (tempfile::TempDir, AppContext, ServerKey) {
        use crate::lsp::registry::ServerKind;

        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let ctx = context();
        aft_engine::test_bridge::search_misc::lsp_startup::install_client(
            &ctx,
            ServerKind::TypeScript(None),
            root.clone(),
            Path::new("/bin/sh"),
            &["-c".into(), "while read line; do :; done".into()],
            note,
        )
        .unwrap();
        (
            dir,
            ctx,
            ServerKey {
                kind: ServerKind::TypeScript(None),
                root,
            },
        )
    }

    #[cfg(unix)]
    #[test]
    fn scoped_runtime_note_discovery_releases_lsp_manager() {
        let (_dir, ctx, key) = context_with_client(Some("selected SDK"));
        let notes = scoped_runtime_notes(&ctx, || {
            assert!(
                ctx.try_lsp().is_some(),
                "producer discovery must run without the LSP manager guard"
            );
            std::collections::HashSet::from([key])
        });
        assert_eq!(notes, vec!["selected SDK"]);
    }
}

#[cfg(test)]
mod incomplete_reason_tests {
    use super::*;

    #[test]
    fn inspect_view_pending_parse_failure_reason_names_files_and_remaining_count() {
        let files = (0..10).map(|i| serde_json::json!({"file": format!("Alfonso/File{i}.swift"), "message": "tree-sitter parse contains syntax errors"})).collect::<Vec<_>>();
        let reason = incomplete_analysis_reason(&serde_json::json!({"parse_errors": files}));
        assert!(
            reason.starts_with("10 files could not be parsed: Alfonso/File0.swift"),
            "{reason}"
        );
        assert!(reason.contains("Alfonso/File4.swift"), "{reason}");
        assert!(
            reason.contains("Alfonso/File4.swift (tree-sitter parse contains syntax errors)"),
            "{reason}"
        );
        assert!(reason.ends_with("+5 more"), "{reason}");
        assert!(!reason.contains("File5.swift"), "{reason}");
    }

    #[test]
    fn unreadable_file_skips_say_how_many_and_why_in_one_line() {
        let capped = serde_json::json!({
            "complete": false,
            "skipped_files": [{ "file": "src/a.ts", "reason": "not valid UTF-8" }],
            "skipped_files_count": 37,
        });
        assert_eq!(
            incomplete_analysis_reason(&capped),
            "37 files skipped (not valid UTF-8)"
        );
        let one = serde_json::json!({
            "complete": false,
            "skipped_files": [{ "file": "src/a.ts", "reason": "not valid UTF-8" }],
            "skipped_files_count": 1,
        });
        assert_eq!(
            incomplete_analysis_reason(&one),
            "1 file skipped (not valid UTF-8)"
        );
        // Categories without a total keep their existing wording.
        let legacy = serde_json::json!({
            "complete": false,
            "skipped_files": [{ "file": "/elsewhere/a.ts", "reason": "outside_project_root" }],
        });
        assert_eq!(
            incomplete_analysis_reason(&legacy),
            "1 file could not be analyzed"
        );
    }
}

#[cfg(test)]
mod status_bar_refresh_tests {
    use super::*;
    use crate::parser::TreeSitterProvider;

    fn ctx() -> AppContext {
        crate::test_context(Box::new(TreeSitterProvider::new()), Default::default())
    }

    #[test]
    fn partial_parse_counts_do_not_enable_other_incomplete_counts() {
        let parse = serde_json::json!({"count": 2, "complete": false,
            "parse_errors": [{"file": "broken.ts", "message": "parse: unexpected EOF"}]});
        for category in [InspectCategory::DeadCode, InspectCategory::UnusedExports] {
            assert_eq!(available_count_from_payload(category, &parse), Some(2));
            for (field, value) in [
                ("unavailable", serde_json::json!(true)),
                ("callgraph_available", serde_json::json!(false)),
                (
                    "parse_errors",
                    serde_json::json!([{ "file": "broken.ts", "message": "read: permission denied" }]),
                ),
                (
                    "skipped_files",
                    serde_json::json!([{ "file": "outside.ts", "reason": "outside_project_root" }]),
                ),
                (
                    "gaps",
                    serde_json::json!([{ "kind": "analysis_incomplete", "reason": "timeout" }]),
                ),
            ] {
                let mut payload = parse.clone();
                payload[field] = value;
                assert_eq!(
                    available_count_from_payload(category, &payload),
                    None,
                    "{field}: {payload}"
                );
            }
        }
        assert_eq!(
            available_count_from_payload(InspectCategory::Cycles, &parse),
            None
        );
    }

    fn outcomes(
        entries: Vec<(InspectCategory, JobOutcome)>,
    ) -> BTreeMap<InspectCategory, JobOutcome> {
        entries.into_iter().collect()
    }

    /// The whole-repository analyses run only inside `aft_inspect`; their
    /// results never reach the status bar, which keeps only E/W and T.
    #[test]
    fn whole_repository_outcomes_leave_the_status_bar_alone() {
        let ctx = ctx();
        refresh_status_bar_counts(
            &ctx,
            &outcomes(vec![
                (
                    InspectCategory::DeadCode,
                    JobOutcome::Fresh {
                        payload: serde_json::json!({ "count": 7 }),
                    },
                ),
                (
                    InspectCategory::Duplicates,
                    JobOutcome::Fresh {
                        payload: serde_json::json!({ "count": 1 }),
                    },
                ),
            ]),
        );
        assert_eq!(
            ctx.status_bar_count_values(),
            crate::test_context(Box::new(TreeSitterProvider::new()), Default::default())
                .status_bar_count_values()
        );
    }

    // A Pending TODO scan (no count produced yet) must NOT populate the bar
    // with a fabricated zero.
    #[test]
    fn pending_todos_do_not_populate_status_bar() {
        let ctx = ctx();
        refresh_status_bar_counts(
            &ctx,
            &outcomes(vec![(InspectCategory::Todos, JobOutcome::pending(true))]),
        );
        assert_eq!(ctx.status_bar_count_values().todos, None);
    }

    // Stale-without-cache is equally untrustworthy — also must not populate.
    #[test]
    fn stale_todos_without_cache_do_not_populate_status_bar() {
        let ctx = ctx();
        refresh_status_bar_counts(
            &ctx,
            &outcomes(vec![(
                InspectCategory::Todos,
                JobOutcome::Stale {
                    cached: None,
                    in_flight: true,
                },
            )]),
        );
        assert_eq!(ctx.status_bar_count_values().todos, None);
    }

    #[test]
    fn fresh_todos_populate_status_bar() {
        let ctx = ctx();
        refresh_status_bar_counts(
            &ctx,
            &outcomes(vec![(
                InspectCategory::Todos,
                JobOutcome::Fresh {
                    payload: serde_json::json!({ "count": 7 }),
                },
            )]),
        );
        let counts = ctx.status_bar_count_values();
        assert_eq!(counts.errors, None);
        assert_eq!(counts.warnings, None);
        assert_eq!(counts.todos, Some(7));
    }
}

#[cfg(test)]
mod render_text_tests {
    use super::*;

    #[test]
    fn inspect_gap_lists_paths_only_with_sections_and_keeps_the_parse_cap() {
        let files = (0..6).map(|index| serde_json::json!({"file": format!("file{index}.ts"), "message": "invalid"})).collect::<Vec<_>>();
        let summary =
            summary_map(serde_json::json!({"cycles": {"complete": false, "parse_errors": files}}));
        let text = render_inspect_text(&summary, &Map::new(), None, &Sections::summary_only());
        assert!(
            text.contains("- Import cycles: 6 files couldn't be parsed."),
            "{text}"
        );
        assert!(!text.contains("file0.ts"), "{text}");
        let detailed = render_inspect_text(&summary, &Map::new(), None, &Sections::all());
        assert!(detailed.contains("file4.ts and 1 more"), "{detailed}");
        assert!(!detailed.contains("file5.ts"), "{detailed}");
    }

    #[test]
    fn inspect_complexity_skips_are_counted_only_after_the_display_cap() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("visible.rs"), "one\ntwo\n").unwrap();
        let summary = summary_map(serde_json::json!({"complexity": {
            "count": 0, "complete": false, "skipped_files_count": 2,
            "skipped_files": [
                {"file": "visible.rs", "reason": "over the 1 MiB size limit"},
                {"file": "hidden.rs", "reason": "over the 1 MiB size limit"}
            ]
        }}));
        let mut details = Map::new();
        attach_complexity_size_skips(&summary, &mut details, root.path(), 1, 0);
        assert_eq!(
            details["complexity_skipped_files"],
            serde_json::json!([
                {"file": "visible.rs", "reason": "over the 1 MiB size limit", "lines": 2, "lines_exact": true}
            ])
        );
        let text = render_inspect_text(&summary, &details, None, &Sections::all());
        assert!(text.contains("Complexity skipped files:\n  visible.rs (2 lines; over the 1 MiB size limit)\nshown 1 of 2 items (cap) · narrow: topK, scope, sections"), "{text}");
        details["complexity_skipped_files"][0]["lines_exact"] = Value::Bool(false);
        assert!(
            render_inspect_text(&summary, &details, None, &Sections::all())
                .contains("visible.rs (at least 2 lines; over the 1 MiB size limit)")
        );
    }

    #[test]
    fn inspect_gap_fixture_golden() {
        use crate::inspect::oxc_engine::{analyze_files, AnalyzeOptions};
        use crate::inspect::scanners::{complexity, metrics};
        use crate::inspect::{InspectJob, JobKey};

        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("flows/board-tidy/1")).unwrap();
        let files = [
            ("broken.mjs", "return;\n".repeat(8)),
            ("flows/board-tidy/1/script.js", "return;\n".to_string()),
            ("script.cjs", "return;\n".to_string()),
            ("large.rs", "// handwritten source\n".repeat(50_000)),
        ];
        let paths = files
            .iter()
            .map(|(name, source)| {
                let path = root.path().join(name);
                std::fs::write(&path, source).unwrap();
                path
            })
            .collect::<Vec<_>>();
        let graph = analyze_files(root.path(), &paths, AnalyzeOptions::default()).unwrap();
        let mut job = InspectJob {
            job_id: 1,
            key: JobKey::for_project_category(InspectCategory::Complexity),
            category: InspectCategory::Complexity,
            scope_files: paths,
            project_root: root.path().to_path_buf(),
            inspect_dir: root.path().join(".aft"),
            config: Arc::new(Config::default()),
            symbol_cache: Arc::new(std::sync::RwLock::new(crate::parser::SymbolCache::new())),
            inspect_writer: true,
            callgraph_writer: true,
            callgraph_snapshot: None,
        };
        let mut summary = Map::new();
        let mut details = summary_map(serde_json::json!({"cycles": []}));
        for category in [
            InspectCategory::Complexity,
            InspectCategory::Metrics,
            InspectCategory::UnusedExports,
            InspectCategory::Cycles,
        ] {
            job.category = category;
            job.key = JobKey::for_project_category(category);
            let result = match category {
                InspectCategory::Complexity => complexity::run_complexity_scan(&job),
                InspectCategory::Metrics => metrics::run_metrics_scan(&job),
                InspectCategory::UnusedExports => {
                    aft_engine::test_bridge::search_misc::inspect::run_unused_exports_scan_with_oxc(
                        &job,
                        Some(&graph),
                    )
                }
                InspectCategory::Cycles => {
                    aft_engine::test_bridge::search_misc::inspect::run_cycles_scan_with_oxc(
                        &job,
                        Some(&graph),
                    )
                }
                _ => unreachable!(),
            };
            let payload = result.outcome.unwrap().aggregate;
            let mut value = summary_for(category, &payload);
            if category_is_incomplete(&payload) {
                value["complete"] = Value::Bool(false);
                value["gaps"] = serde_json::json!(incomplete_category_gaps(category, &payload));
                for key in ["parse_errors", "skipped_files", "skipped_files_count"] {
                    if let Some(field) = payload.get(key) {
                        value[key] = field.clone();
                    }
                }
            }
            summary.insert(category.as_str().to_string(), value);
        }
        attach_complexity_size_skips(&summary, &mut details, root.path(), 40, 0);
        let text = render_inspect_text(&summary, &details, None, &Sections::summary_only());
        assert_eq!(graph.errors.len(), 1);
        for path in ["flows/board-tidy/1/script.js", "script.cjs"] {
            let fact = graph
                .facts
                .iter()
                .find(|fact| fact.path.ends_with(path))
                .unwrap();
            assert!(fact.parse_error.is_none());
            assert!(fact.exports.is_empty());
        }
        assert_eq!(
            text,
            concat!(
            "PARTIAL: Over 1 MiB, skipped by complexity and metrics. 2 more gaps at the end.\n\n",
            "Complexity: 0 functions at 10 or more.\n",
            "Import cycles: 0\n",
            "Unused exports: 0\n",
            "A symbol used only from files that could not be parsed may appear in this list.\n\n",
            "Not checked:\n",
            "- Over 1 MiB, skipped by complexity and metrics: large.rs.\n",
            "- Import cycles: 1 file couldn't be parsed.\n",
            "- Unused exports: 1 file couldn't be parsed."
        )
        );
        let response = Response::success(
            "inspect-fixture",
            serde_json::json!({
                "inspect_terminal": "partial", "text": text,
                "partial_reason": partial_summary_reason(&summary, &Sections::summary_only()),
                "summary": summary, "details": details,
            }),
        );
        assert_eq!(crate::subc_format::format_inspect_for_test(&response), text);
    }

    fn summary_map(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap_or_default()
    }

    fn render(summary: Value) -> String {
        render_inspect_text(
            &summary_map(summary),
            &Map::new(),
            None,
            &Sections::summary_only(),
        )
    }

    fn render_with_details(summary: Value, details: Value) -> String {
        render_inspect_text(
            &summary_map(summary),
            &summary_map(details),
            None,
            &Sections::summary_only(),
        )
    }

    #[test]
    fn scoped_unfinished_producer_has_one_status_line_golden() {
        let summary = summary_map(serde_json::json!({
            "diagnostics": {"complete": false, "by_producer": {}, "gaps": [
                {"kind": "checking_producer", "producer": "rust", "root": ".",
                 "reason": "rust-analyzer: cargo check still running; retry"},
                {"kind": "uncovered_file", "file": "src/lib.rs",
                 "cause": {"producer": "rust", "root": ".",
                           "reason": "still checking: rust-analyzer: cargo check still running; retry"}}
            ], "coverage": {"files": 1, "authoritative": 0},
            "uncovered_file_groups": [{"producer": "rust", "root": ".", "files": 1,
                "reason": "still checking: rust-analyzer: cargo check still running; retry"}]},
            "complexity": {"count": 0, "threshold": 10},
            "todos": {"count": 0}
        }));
        let details =
            summary_map(serde_json::json!({"diagnostics_uncovered_files": ["src/lib.rs"]}));
        let text = render_inspect_text(
            &summary,
            &details,
            Some((1, 1, ScopeCompleteness::Complete)),
            &Sections::summary_only(),
        );
        assert_eq!(text, "PARTIAL: Rust wasn't checked for errors (the checker is still starting). Retry in about a minute.\n\nscope: 1 root, 1 file\n\nComplexity: 0 functions at 10 or more.\n\nNot checked:\n- Rust errors: 1 file; the checker is still starting. Retry in about a minute.");
        let response = Response::success(
            "scoped-inspect",
            serde_json::json!({
                "inspect_terminal": "partial", "partial_reason": partial_summary_reason(&summary, &Sections::summary_only()),
                "text": text, "summary": summary, "details": details,
                "wait_stamp": {"text": "waited: yes; completed: lsp_start, lsp_quiescence",
                    "phases": [{"id": "lsp_start", "producer": "rust"}]}
            }),
        );
        assert_eq!(crate::subc_format::format_inspect_for_test(&response), text);
    }

    #[test]
    fn unscoped_fresh_body_names_languages_checked_golden() {
        assert_eq!(render(serde_json::json!({
            "duplicates": {"count": 0, "duplicated_lines": 0, "total_analyzed_lines": 968281},
            "complexity": {"count": 1, "threshold": 10,
                "worst": {"file": "outside.ts", "function": "perform", "complexity": 215}},
            "dead_code": {"count": 0, "test_only_count": 479},
            "unused_exports": {"count": 0, "test_only_count": 35},
            "todos": {"count": 0},
            "diagnostics": {"errors": 0, "warnings": 0, "info": 0, "hints": 0, "by_producer": {"typescript": {"errors": 0, "warnings": 0}, "python": {"errors": 0, "warnings": 0}}}
        })), "FRESH\n\nErrors and warnings: none in Python or TypeScript.\n\nDuplicates: 0 duplicated lines (0.0% of 968281 analyzed lines) across 0 files, 0 groups\nComplexity: 1 functions at 10 or more (worst: outside.ts::perform, 215).\nDead code: 0\n  test-only usage: 479:\nUnused exports: 0\n  test-only usage: 35:");
    }

    #[test]
    fn scoped_fixture_output_excludes_outside_duplicates_complexity_and_test_only_findings() {
        let scope = JobScope::from_roots("/repo", vec![PathBuf::from("/repo/src/in.rs")]);
        let payloads = [
            (
                InspectCategory::Duplicates,
                serde_json::json!({
                    "count": 1, "duplicated_lines": 40, "total_analyzed_lines": 968281,
                    "items": [{"files": ["src/out.rs:1-20", "src/other.rs:1-20"]}]
                }),
            ),
            (
                InspectCategory::Complexity,
                serde_json::json!({
                    "count": 1, "threshold": 10,
                    "worst": {"file": "src/out.rs", "function": "perform", "complexity": 215},
                    "items": [{"file": "src/out.rs", "function": "perform", "complexity": 215}]
                }),
            ),
            (
                InspectCategory::DeadCode,
                serde_json::json!({
                    "count": 0, "test_only_count": 479, "items": [],
                    "test_only_items": [{"file": "src/out.rs", "symbol": "outside"}],
                    "test_only_top": [{"file": "src/out.rs", "symbol": "outside"}]
                }),
            ),
            (
                InspectCategory::UnusedExports,
                serde_json::json!({
                    "count": 0, "test_only_count": 35, "items": [],
                    "test_only_items": [{"file": "src/out.rs", "symbol": "outside"}],
                    "test_only_top": [{"file": "src/out.rs", "symbol": "outside"}]
                }),
            ),
        ];
        let summary = payloads
            .into_iter()
            .map(|(category, payload)| {
                let filtered = aft_engine::test_bridge::search_misc::inspect::filter_payload_for_scope_for_test(payload, &scope);
                (
                    category.as_str().to_string(),
                    summary_for(category, &filtered),
                )
            })
            .collect();
        assert_eq!(render_inspect_text(&summary, &Map::new(), Some((1, 1, ScopeCompleteness::Complete)), &Sections::summary_only()),
            "FRESH\n\nscope: 1 root, 1 file\n\nDuplicates: 0 groups touch the scope\nComplexity: 0 functions at 10 or more.\nDead code: 0\nUnused exports: 0");
    }

    #[test]
    fn aggregate_gap_renders_category_and_reason_without_a_producer() {
        let text = render(serde_json::json!({
            "dead_code": {
                "unavailable": true,
                "complete": false,
                "gaps": [{
                    "kind": "analysis_incomplete",
                    "reason": "tier2 dead_code aggregate did not complete; retry aft_inspect"
                }]
            }
        }));
        assert!(
            text.contains("- Dead code: no result for this project."),
            "{text}"
        );
        assert!(!text.contains("producer"), "{text}");
    }

    #[test]
    fn renders_unavailable_dead_code_without_a_zero_count() {
        let text = render(serde_json::json!({
            "dead_code": { "callgraph_available": false }
        }));

        assert_eq!(text, "PARTIAL: Dead code: no result for this project.\n\nNot checked:\n- Dead code: no result for this project.");
        assert!(!text.contains("Dead code: 0"));
    }

    #[test]
    fn renders_complexity_summary_and_drill_down() {
        let text = render_with_details(
            serde_json::json!({
                "complexity": {
                    "count": 2,
                    "threshold": 10,
                    "worst": {
                        "file": "tests/hot.rs",
                        "function": "test_hotspot",
                        "line": 9,
                        "complexity": 99,
                    },
                },
            }),
            serde_json::json!({
                "complexity": [{
                    "file": "src/product.rs",
                    "function": "product_hotspot",
                    "line": 5,
                    "complexity": 10,
                    "language": "rust",
                }],
            }),
        );

        assert!(
            text.contains(
                "Complexity: 2 functions at 10 or more (worst: tests/hot.rs::test_hotspot, 99)."
            ),
            "{text}"
        );
        assert!(
            text.contains("  src/product.rs:5 product_hotspot (10)"),
            "{text}"
        );
    }

    #[test]
    fn renders_todo_detail_rows_when_drilled_into() {
        let text = render_with_details(
            serde_json::json!({ "todos": { "count": 2, "by_kind": { "BUG": 1, "TODO": 1 } } }),
            serde_json::json!({
                "todos": [
                    { "file": "src/a.ts", "line": 10, "marker": "BUG", "text": "leak here" },
                    { "file": "src/b.ts", "line": 4, "marker": "TODO", "text": "wire it" },
                ]
            }),
        );
        // Summary line still present, plus per-item rows.
        assert!(
            text.contains("TODOs: 2 (BUG 1, TODO 1)"),
            "summary:\n{text}"
        );
        assert!(
            text.contains("  src/a.ts:10 BUG leak here"),
            "row a:\n{text}"
        );
        assert!(text.contains("  src/b.ts:4 TODO wire it"), "row b:\n{text}");
    }

    #[test]
    fn omits_todo_detail_rows_without_drill_in() {
        // No details → count/by_kind only, no per-item rows (default compact).
        let text = render(serde_json::json!({
            "todos": { "count": 2, "by_kind": { "BUG": 1, "TODO": 1 } }
        }));
        assert!(
            text.contains("TODOs: 2 (BUG 1, TODO 1)"),
            "summary:\n{text}"
        );
        assert!(!text.contains("\n  "), "no detail rows expected:\n{text}");
    }

    #[test]
    fn renders_populated_categories_highest_signal_first() {
        let text = render(serde_json::json!({
            "duplicates": {
                "count": 2,
                "top": [
                    { "cost": 1083, "files": ["a/x.ts:1-9", "b/x.ts:1-9"] },
                    { "cost": 500, "files": ["a/y.ts:1-3", "b/y.ts:1-3"] },
                ],
            },
            "dead_code": {
                "count": 357,
                "by_language": { "rust": 214, "typescript": 143 },
                "top": [ { "file": "crates/aft/src/x.rs", "symbol": "foo" } ],
            },
            "unused_exports": {
                "count": 1,
                "top": [ { "file": "packages/aft-bridge/src/log.ts", "symbol": "sessionLog" } ],
            },
            "todos": { "count": 8, "by_kind": { "BUG": 2, "TODO": 3 } },
        }));

        // Order: duplicates → dead_code → unused_exports → todos.
        let dup = text.find("Duplicates:").expect("duplicates");
        let dead = text.find("Dead code:").expect("dead code");
        let unused = text.find("Unused exports:").expect("unused");
        let todos = text.find("TODOs:").expect("todos");
        assert!(
            dup < dead && dead < unused && unused < todos,
            "wrong order:\n{text}"
        );

        // Cost-ranked duplicate rows with `==` separator between the file pair.
        assert!(
            text.contains("1083  a/x.ts:1-9 == b/x.ts:1-9"),
            "dup row:\n{text}"
        );
        // The dead-code language breakdown puts the largest count first.
        assert!(
            text.contains("Dead code: 357 (Rust 214, TypeScript 143):"),
            "dead head:\n{text}"
        );
        assert!(
            text.contains("  crates/aft/src/x.rs::foo"),
            "dead row:\n{text}"
        );
        assert!(
            text.contains("  packages/aft-bridge/src/log.ts::sessionLog"),
            "unused row:\n{text}"
        );
        assert!(text.contains("TODOs: 8 (BUG 2, TODO 3)"), "todos:\n{text}");

        // Metrics + scanner_state are NOT in the agent text.
        assert!(!text.contains("loc"), "metrics leaked into text:\n{text}");
        assert!(
            !text.contains("scanner_state"),
            "scanner_state leaked:\n{text}"
        );
        // This fixture has no diagnostic findings or status bar.
        assert!(
            !text.contains("diagnostics"),
            "unexpected diagnostics:\n{text}"
        );
        assert!(
            !text.contains("[AFT"),
            "status bar must be plugin-appended:\n{text}"
        );
    }

    #[test]
    fn renders_test_only_usage_after_headline_items() {
        let text = render_with_details(
            serde_json::json!({
                "dead_code": {
                    "count": 1,
                    "top": [ { "file": "src/api.ts", "symbol": "plantedDead" } ],
                    "test_only_count": 2,
                    "test_only_top": [
                        { "file": "src/api.ts", "symbol": "testOnly", "used_by": ["api.test.ts"] },
                    ],
                },
                "unused_exports": {
                    "count": 0,
                    "top": [],
                    "test_only_count": 1,
                    "test_only_top": [
                        { "file": "src/barrel-target.ts", "symbol": "throughBarrel", "used_by": ["barrel.test.ts"] },
                    ],
                }
            }),
            serde_json::json!({
                "dead_code": [ { "file": "src/api.ts", "symbol": "plantedDead" } ],
                "dead_code_test_only": [
                    { "file": "src/api.ts", "symbol": "testOnly", "used_by": ["api.test.ts"] },
                    { "file": "src/barrel-target.ts", "symbol": "throughBarrel", "used_by": ["barrel.test.ts"] },
                ],
            }),
        );

        assert!(text.contains("Dead code: 1:"), "{text}");
        assert!(text.contains("  src/api.ts::plantedDead"), "{text}");
        assert!(text.contains("  test-only usage: 2:"), "{text}");
        assert!(
            text.contains("    src/api.ts::testOnly — used by api.test.ts"),
            "{text}"
        );
        assert!(
            text.contains("    src/barrel-target.ts::throughBarrel — used by barrel.test.ts"),
            "{text}"
        );
        assert!(text.contains("Unused exports: 0"), "{text}");
        assert!(
            text.contains("    src/barrel-target.ts::throughBarrel — used by barrel.test.ts"),
            "{text}"
        );
    }

    #[test]
    fn renders_dead_code_unsupported_languages_as_one_gap() {
        let mut payload = serde_json::json!({"count": 0, "items": []});
        crate::inspect::job::attach_dead_code_language_coverage(
            &mut payload,
            &[
                PathBuf::from("src/app.py"),
                PathBuf::from("src/App.java"),
                PathBuf::from("src/lib.rs"),
            ],
        );
        let mut summary = summary_for(InspectCategory::DeadCode, &payload);
        summary["complete"] = false.into();
        summary["gaps"] = payload["gaps"].clone();
        let text = render(serde_json::json!({"dead_code":summary}));

        assert!(
            text.contains("- Dead code: no analysis for Java (1 file) and Python (1)."),
            "dead-code skipped language note missing:\n{text}"
        );
    }

    #[test]
    fn renders_generated_usage_after_headline_items() {
        let text = render_with_details(
            serde_json::json!({
                "duplicates": {
                    "count": 1,
                    "generated_count": 1,
                    "total_groups": 2,
                    "duplicated_lines": 6,
                    "duplicated_percent": 3.0,
                    "duplicated_file_count": 2,
                    "total_analyzed_lines": 200,
                    "top": [
                        { "cost": 10, "files": ["src/a.ts:1-3", "src/b.ts:1-3"] },
                    ],
                    "generated_top": [
                        { "cost": 100, "files": ["gen/a.ts:1-9", "gen/b.ts:1-9"], "generated": true },
                    ],
                },
                "dead_code": {
                    "count": 1,
                    "generated_count": 2,
                    "total_count": 3,
                    "top": [ { "file": "src/hand.ts", "symbol": "handDead" } ],
                    "generated_top": [
                        { "file": "gen/schema_pb.ts", "symbol": "generatedPathDead", "generated": true },
                    ],
                },
                "unused_exports": {
                    "count": 0,
                    "generated_count": 1,
                    "total_count": 1,
                    "top": [],
                    "generated_top": [
                        { "file": "src/banner.ts", "symbol": "bannerUnused", "generated": true },
                    ],
                }
            }),
            serde_json::json!({
                "duplicates": [
                    { "cost": 10, "files": ["src/a.ts:1-3", "src/b.ts:1-3"] },
                    { "cost": 100, "files": ["gen/a.ts:1-9", "gen/b.ts:1-9"], "generated": true },
                ],
                "duplicates_generated": [
                    { "cost": 100, "files": ["gen/a.ts:1-9", "gen/b.ts:1-9"], "generated": true },
                ],
                "dead_code": [
                    { "file": "src/hand.ts", "symbol": "handDead" },
                    { "file": "gen/schema_pb.ts", "symbol": "generatedPathDead", "generated": true },
                ],
                "dead_code_generated": [
                    { "file": "gen/schema_pb.ts", "symbol": "generatedPathDead", "generated": true },
                    { "file": "src/banner.ts", "symbol": "bannerDead", "generated": true },
                ],
            }),
        );

        assert!(
            text.contains("Duplicates: 6 duplicated lines (3.0% of 200 analyzed lines) across 2 files, 1 group (generated: 1) (top by cost):"),
            "{text}"
        );
        assert!(
            text.contains("  10  src/a.ts:1-3 == src/b.ts:1-3"),
            "{text}"
        );
        assert!(text.contains("  generated: 1:"), "{text}");
        assert!(
            text.contains("    100  gen/a.ts:1-9 == gen/b.ts:1-9"),
            "{text}"
        );

        assert!(text.contains("Dead code: 1 (generated: 2):"), "{text}");
        assert!(text.contains("  src/hand.ts::handDead"), "{text}");
        assert!(
            text.contains("    gen/schema_pb.ts::generatedPathDead"),
            "{text}"
        );
        assert!(text.contains("    src/banner.ts::bannerDead"), "{text}");

        assert!(text.contains("Unused exports: 0 (generated: 1)"), "{text}");
        assert!(text.contains("    src/banner.ts::bannerUnused"), "{text}");
    }

    #[test]
    fn renders_duplicate_framing_suppression_and_extraction_suggestions() {
        let text = render(serde_json::json!({
            "duplicates": {
                "count": 1,
                "total_groups": 1,
                "duplicated_lines": 42,
                "duplicated_percent": 10.4,
                "duplicated_file_count": 3,
                "total_analyzed_lines": 404,
                "mirror_suppressed_groups": 2,
                "marker_suppressed_groups": 1,
                "top": [
                    { "cost": 1083, "files": ["a/x.ts:1-9", "b/x.ts:1-9", "c/x.ts:1-9"] }
                ]
            }
        }));

        assert!(
            text.contains(
                "Duplicates: 42 duplicated lines (10.4% of 404 analyzed lines) across 3 files, 1 group; 3 expected copies not counted (top by cost):"
            ),
            "{text}"
        );
        assert!(
            !text.contains("  2 mirror groups suppressed"),
            "suppression stats must not render as list items: {text}"
        );
        assert!(
            text.contains("suggestion: consider extracting into a shared module"),
            "{text}"
        );
    }

    #[test]
    fn zero_counts_render_as_clean_zero() {
        let text = render(serde_json::json!({
            "duplicates": { "count": 0 },
            "dead_code": { "count": 0, "by_language": {} },
            "unused_exports": { "count": 0 },
            "todos": { "count": 0 },
        }));
        assert!(text.contains("Duplicates: 0"), "{text}");
        assert!(text.contains("Dead code: 0"), "{text}");
        assert!(text.contains("Unused exports: 0"), "{text}");
        // Zero todos are omitted entirely (no noise).
        assert!(
            !text.contains("TODOs:"),
            "zero todos should be omitted:\n{text}"
        );
    }

    #[test]
    fn fresh_text_never_renders_status_sentinels() {
        let text = render(serde_json::json!({
            "duplicates": { "count": 1, "top": [] },
            "dead_code": { "count": 1, "top": [] },
        }));
        assert!(!text.contains("pending"), "{text}");
        assert!(!text.contains("stale"), "{text}");
    }

    #[test]
    fn fresh_text_has_no_cache_state_note() {
        let text = render_inspect_text(&Map::new(), &Map::new(), None, &Sections::summary_only());
        assert!(
            !text.contains("note:"),
            "fresh text must not describe partial state: {text}"
        );
    }

    // Fresh summaries are derived only from verified category payloads.
    #[test]
    fn fresh_summary_has_no_stale_flag() {
        let payload = serde_json::json!({ "count": 357, "by_language": { "rust": 214 } });
        let summary = summary_for(InspectCategory::DeadCode, &payload);
        assert_eq!(summary.get("count").and_then(Value::as_u64), Some(357));
        assert!(summary.get("stale").is_none(), "{summary}");
        assert!(summary.get("status").is_none(), "{summary}");
    }

    // Diagnostics summaries retain only verified severity totals.
    #[test]
    fn diagnostics_summary_has_only_verified_counts() {
        let summary = diagnostics_summary_for(&serde_json::json!({
            "errors": 1,
            "warnings": 2,
            "info": 3,
            "hints": 4,
        }));
        assert_eq!(
            summary,
            serde_json::json!({
                "errors": 1,
                "warnings": 2,
                "info": 3,
                "hints": 4,
            })
        );
    }
}

#[cfg(test)]
mod fresh_payload_tests {
    use aft_engine::test_bridge::search_misc::inspect::InspectManagerTest as _;
    use std::path::PathBuf;
    use std::sync::{Arc, RwLock};

    use super::*;
    use crate::config::Config;
    use crate::parser::SymbolCache;

    #[test]
    fn inspect_reply_skips_only_selected_categories_in_drilldowns() {
        let summary = serde_json::json!({
            "dead_code": {"not_computed": true},
            "unused_exports": {"not_computed": true},
            "diagnostics": {"complete": true, "errors": 0, "warnings": 0, "info": 0, "hints": 0}
        });
        let sections = [
            (serde_json::json!("diagnostics"), None),
            (serde_json::json!(["diagnostics"]), None),
            (
                serde_json::json!(["diagnostics", "dead_code"]),
                Some("Dead code"),
            ),
            (
                serde_json::json!("all"),
                Some("Dead code and Unused exports"),
            ),
            (Value::Null, Some("Dead code and Unused exports")),
        ];
        for (requested, expected) in sections {
            let sections = parse_sections(Some(&requested)).unwrap();
            let text =
                render_inspect_text(summary.as_object().unwrap(), &Map::new(), None, &sections);
            assert_eq!(
                text.lines()
                    .find(|line| line.contains("not checked for this scope")),
                expected
                    .map(|labels| format!(
                        "- {labels}: not checked for this scope; run aft_inspect without scope."
                    ))
                    .as_deref(),
                "{text}"
            );
            if sections.includes(InspectCategory::Diagnostics) {
                assert!(text.contains("diagnostics: 0 errors"), "{text}");
            }
        }
    }

    #[test]
    fn inspect_reply_macro_hints_do_not_take_diagnostic_slots() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config::default(),
        );
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Diagnostics,
            serde_json::json!({"errors": 1, "warnings": 0, "info": 0, "hints": 2, "items": [
                {"file": "src/main.rs", "line": 1, "column": 1, "severity": "hint",
                 "message": "proc-macro expansion is disabled", "source": "rust-analyzer", "complete": true},
                {"file": "src/main.rs", "line": 1, "column": 1, "severity": "hint",
                 "message": "async_trait: proc-macro expansion is disabled", "source": "rust-analyzer", "complete": true},
                {"file": "src/main.rs", "line": 2, "column": 1, "severity": "hint",
                 "message": "tokio::test: proc-macro expansion is disabled (analyzer warming)", "source": "rust-analyzer", "complete": false},
                {"file": "src/main.rs", "line": 3, "column": 1, "severity": "error",
                 "message": "missing field", "source": "rust-analyzer", "complete": true},
                {"file": "src/main.rs", "line": 4, "column": 1, "severity": "hint",
                 "message": "proc-macro expansion is disabled", "source": "other", "complete": true}
            ]}),
        );
        for sections in [Sections::summary_only(), Sections::all()] {
            let first = build_inspect_payload(&snapshot(), &payloads, &sections, 1, &ctx, None);
            let text = first["text"].as_str().unwrap();
            if sections.includes(InspectCategory::Diagnostics) {
                assert!(
                    text.contains("proc-macro expansion is disabled at 2 locations"),
                    "{text}"
                );
                assert!(text.contains("1 from a warming analyzer"), "{text}");
                assert_eq!(text.matches("proc-macro expansion is disabled").count(), 1);
                assert!(
                    text.contains("src/main.rs:3:1 error missing field"),
                    "{text}"
                );
                assert!(text.contains("shown 1 of 2 items (cap)"), "{text}");
            } else {
                assert!(text.contains("src/main.rs:3: missing field"), "{text}");
                assert!(!text.contains("proc-macro expansion is disabled"), "{text}");
            }
            assert_eq!(
                first["details"]["diagnostics_list_envelope"]["next_offset"],
                1
            );
            assert_eq!(first["summary"]["diagnostics"]["hints"], 2);
            assert_eq!(
                first["summary"]["diagnostics"]["proc_macro_disabled"],
                serde_json::json!({"locations": 2, "warming_locations": 1})
            );
            let second = build_inspect_payload_with_offset(
                &snapshot(),
                &payloads,
                &sections,
                1,
                1,
                &ctx,
                None,
                None,
            );
            assert_eq!(second["details"]["diagnostics"][0]["source"], "other");
            assert_eq!(
                second["details"]["diagnostics_list_envelope"]["next_offset"],
                Value::Null
            );
        }
    }

    #[test]
    fn worker_cargo_policy_keeps_other_same_root_gaps_retryable() {
        let summary = serde_json::json!({"diagnostics": {"complete": false, "gaps": [
            {"kind": "cargo_check_disabled_for_worker", "reason_code": "cargo_check_disabled_for_worker",
             "producer": "rust", "root": ".",
             "reason": "cargo_check_disabled_for_worker: compile diagnostics are rust-analyzer-only for this session",
             "suggestion": "Run cargo check via runon: \"linux,4c\" for compiler diagnostics."},
            {"kind": "failed_producer", "producer": "rust", "root": ".",
             "reason": "rust_analyzer_capacity_exhausted: worker-policy process cap=2 reached"}
        ]}});
        let reason =
            partial_summary_reason(summary.as_object().unwrap(), &Sections::summary_only())
                .unwrap();
        assert_eq!(reason, "diagnostics unknown: rust-analyzer @ .: cargo_check_disabled_for_worker: compile diagnostics are rust-analyzer-only for this session. Run cargo check via runon: \"linux,4c\" for compiler diagnostics.; rust-analyzer @ .: rust_analyzer_capacity_exhausted: worker-policy process cap=2 reached; retry aft_inspect.");
    }

    #[test]
    fn disabled_inspect_categories_render_off_and_never_partial() {
        let mut snapshot = snapshot();
        let mut config = (*snapshot.config).clone();
        config.inspect.categories = serde_json::from_value(serde_json::json!({
            "diagnostics":false, "todos":false, "dead_code":false, "unused_exports":false,
            "duplicates":false, "cycles":false, "complexity":false,
        }))
        .unwrap();
        snapshot.config = Arc::new(config);
        let mut payloads = fresh_payloads_for_all_categories();
        // Stale/incomplete old cache rows must not leak into an off category.
        for category in InspectCategory::active()
            .iter()
            .filter(|category| **category != InspectCategory::Metrics)
        {
            payloads.insert(*category, serde_json::json!({"unavailable":true,"complete":false,"gaps":[{"reason":"stale old cache"}]}));
        }
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let roots = [PathBuf::from("/repo/src")];
        for scope in [None, Some((roots.as_slice(), 2, true))] {
            let payload =
                build_inspect_payload(&snapshot, &payloads, &Sections::all(), 10, &ctx, scope);
            let response = build_inspect_terminal(
                "off",
                &InspectPhaseLog::for_request("off"),
                InspectTerminal::Fresh(payload, Sections::summary_only()),
            );
            assert_eq!(
                response.data["inspect_terminal"], "fresh",
                "{}",
                response.data
            );
            assert_eq!(response.data["complete"], true);
            let text = response.data["text"].as_str().unwrap();
            for key in crate::config::InspectCategories::KEYS {
                assert!(
                    text.contains(&format!("{}: off for this project.", text_gaps::label(key))),
                    "{text}"
                );
                assert_eq!(
                    response.data["summary"][key],
                    serde_json::json!({"off":true,"complete":true})
                );
            }
            assert!(!text.contains("PARTIAL"), "{text}");
        }
    }

    #[test]
    fn disabled_inspect_categories_tool_call_dispatches_no_tier2_jobs() {
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(tmp.path());
        let source = root.join("lib.ts");
        std::fs::write(&source, "export const unused = 1; // TODO: fixture\n").unwrap();
        let mut config = Config {
            project_root: Some(root.clone()),
            storage_dir: Some(root.join("storage")),
            harness: Some(crate::harness::Harness::Opencode),
            ..Config::default()
        };
        config.inspect.categories = serde_json::from_value(serde_json::json!({
            "diagnostics":false, "todos":false, "dead_code":false, "unused_exports":false,
            "duplicates":false, "cycles":false, "complexity":false,
        }))
        .unwrap();
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_harness(crate::harness::Harness::Opencode);
        // Warm the symbol cache before dispatch so the test measures which categories run,
        // not whether the first TypeScript parse fits the scanner's deadline.
        crate::parser::FileParser::with_symbol_cache(ctx.symbol_cache())
            .extract_symbols(&source)
            .expect("cache the fixture's TypeScript symbols");
        let manager = ctx.inspect_manager();
        let metrics_wait = manager.non_expiring_scanner_wait_for_test(InspectCategory::Metrics);
        for params in [serde_json::json!({}), serde_json::json!({"scope":source})] {
            let req = RawRequest {
                id: "off".to_string(),
                command: "inspect".to_string(),
                lsp_hints: None,
                session_id: None,
                params,
            };
            let response = handle_inspect(&req, &ctx);
            assert!(response.success, "{}", response.data);
            assert_eq!(response.data["complete"], true, "{}", response.data);
            assert_eq!(response.data["summary"]["metrics"]["symbols"], 1);
            assert!(response.data["text"]
                .as_str()
                .unwrap()
                .contains("Dead code: off for this project."));
            assert_eq!(manager.reuse_start_count_for_test(), 0);
            assert_eq!(manager.source_scan_files_for_test(), 0);
            assert_eq!(ctx.lsp().server_count(), 0);
        }
        assert!(
            metrics_wait.worker_was_held(),
            "delayed metrics worker hook was not reached"
        );
    }

    pub(super) fn snapshot() -> InspectSnapshot {
        InspectSnapshot::new(
            PathBuf::from("/repo"),
            PathBuf::from("/repo/.aft"),
            Arc::new(Config::default()),
            Arc::new(RwLock::new(SymbolCache::new())),
        )
    }

    pub(super) fn fresh_payloads_for_all_categories() -> BTreeMap<InspectCategory, Value> {
        InspectCategory::active()
            .iter()
            .copied()
            .map(|category| {
                let payload = match category {
                    InspectCategory::Diagnostics => serde_json::json!({
                        "errors": 2,
                        "warnings": 0,
                        "info": 0,
                        "hints": 0,
                        "items": [
                            { "file": "src/a.rs", "line": 1, "severity": "error" },
                            { "file": "src/b.rs", "line": 2, "severity": "error" },
                        ],
                    }),
                    InspectCategory::Metrics => serde_json::json!({
                        "files": 2,
                        "symbols": 3,
                        "loc": 10,
                    }),
                    InspectCategory::Todos => serde_json::json!({ "count": 1, "by_kind": {} }),
                    InspectCategory::DeadCode | InspectCategory::UnusedExports => {
                        serde_json::json!({ "count": 1, "items": [] })
                    }
                    InspectCategory::Duplicates => serde_json::json!({ "count": 1, "groups": [] }),
                    InspectCategory::Cycles => serde_json::json!({ "count": 0, "largest": 0 }),
                    InspectCategory::Complexity => serde_json::json!({
                        "count": 1,
                        "threshold": 10,
                        "worst": { "file": "src/complex.rs", "function": "hot", "line": 3, "complexity": 12 },
                        "items": [{ "file": "src/complex.rs", "function": "hot", "line": 3, "complexity": 12, "language": "rust" }],
                    }),
                    _ => unreachable!("only active categories are emitted"),
                };
                (category, payload)
            })
            .collect()
    }

    pub(super) fn header_response(
        payloads: &BTreeMap<InspectCategory, Value>,
        sections: &Sections,
    ) -> Response {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let payload = build_inspect_payload(&snapshot(), payloads, sections, 1, &ctx, None);
        build_inspect_terminal(
            "inspect-category-header",
            &InspectPhaseLog::for_request("inspect-category-header"),
            InspectTerminal::Fresh(payload, sections.clone()),
        )
    }

    fn assert_header(response: &Response, expected: &str, complete: bool) {
        assert_eq!(response.data["complete"], complete, "{}", response.data);
        assert_eq!(
            response.data["inspect_terminal"],
            if complete { "fresh" } else { "partial" }
        );
        let text = crate::subc_format::format_inspect_for_test(response);
        assert_eq!(text.lines().next(), Some(expected), "{text}");
        assert_eq!(
            text.lines()
                .filter(|line| line.starts_with("PARTIAL: ") || *line == "FRESH")
                .count(),
            1
        );
    }

    #[test]
    fn header_dead_code_pending_with_complete_diagnostics_is_partial() {
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(InspectCategory::DeadCode, serde_json::json!({
            "unavailable": true, "complete": false,
            "building": {"state": "building", "progress": "projection"},
            "gaps": [{"kind": "analysis_incomplete", "reason": "building projection; estimated remaining 10ms"}]
        }));
        for sections in [Sections::summary_only(), Sections::all()] {
            let response = header_response(&payloads, &sections);
            assert_header(
                &response,
                "PARTIAL: Dead code: still building. Retry in about a minute.",
                false,
            );
            assert!(response.data["text"]
                .as_str()
                .unwrap()
                .contains("- Dead code: still building. Retry in about a minute."));
        }
    }

    #[test]
    fn header_every_category_complete_is_fresh() {
        assert_header(
            &header_response(
                &fresh_payloads_for_all_categories(),
                &Sections::summary_only(),
            ),
            "FRESH",
            true,
        );
    }

    #[test]
    fn header_complete_but_truncated_stays_fresh() {
        let response = header_response(&fresh_payloads_for_all_categories(), &Sections::all());
        assert!(response.data["details"]["diagnostics_list_envelope"].is_object());
        assert_eq!(
            response.data["details"]["diagnostics"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(response.data["summary"]["diagnostics"]["errors"], 2);
        assert_header(&response, "FRESH", true);
    }

    #[test]
    fn header_not_analyzed_languages_stay_fresh() {
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.get_mut(&InspectCategory::DeadCode).unwrap()["languages_skipped"] =
            serde_json::json!(["bash", "toml"]);
        let response = header_response(&payloads, &Sections::all());
        assert_eq!(
            response.data["summary"]["dead_code"]["languages_skipped"],
            serde_json::json!(["bash", "toml"])
        );
        assert_header(&response, "FRESH", true);
    }

    #[test]
    fn header_scoped_policy_skips_are_partial_when_requested() {
        let mut payloads = fresh_payloads_for_all_categories();
        for category in InspectCategory::active()
            .iter()
            .filter(|category| category.is_tier2())
        {
            payloads.insert(*category, serde_json::json!({
                "not_computed": true, "unavailable": true, "complete": false,
                "gaps": [{"kind": "tier2_unavailable", "reason": "analysis not ready; scoped inspection does not wait for Tier-2"}]
            }));
        }
        let response = header_response(&payloads, &Sections::all());
        let notice = "Dead code, Unused exports, Duplicates, Import cycles and Complexity: not checked for this scope; run aft_inspect without scope.";
        assert_header(&response, &format!("PARTIAL: {notice}"), false);
        assert_eq!(response.data["gaps"].as_array().unwrap().len(), 5);
        let text = response.data["text"].as_str().unwrap();
        assert_eq!(
            text.lines()
                .filter(|line| line.strip_prefix("- ") == Some(notice))
                .count(),
            1,
            "{text}"
        );
        assert!(
            !text.contains("Dead code: 0") && !text.contains("Duplicates: 0"),
            "{text}"
        );
        assert_eq!(response.data["summary"]["dead_code"]["complete"], false);
        let summary = header_response(&payloads, &Sections::summary_only());
        assert_header(&summary, "FRESH", true);
        assert!(summary.data.get("gaps").is_none(), "{}", summary.data);
    }

    #[test]
    fn header_scoped_cached_incomplete_analysis_is_still_partial() {
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(InspectCategory::DeadCode, serde_json::json!({
            "callgraph_available": false, "callgraph_unavailable_reason": "cached callgraph unavailable"
        }));
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let payload = build_inspect_payload(
            &snapshot(),
            &payloads,
            &Sections::all(),
            1,
            &ctx,
            Some((&[PathBuf::from("/repo/src")], 2, true)),
        );
        let response = build_inspect_terminal(
            "scoped-cached-gap",
            &InspectPhaseLog::for_request("scoped-cached-gap"),
            InspectTerminal::Fresh(payload, Sections::summary_only()),
        );
        assert_header(
            &response,
            "PARTIAL: Dead code: no result for this project.",
            false,
        );
        assert!(response.data["text"]
            .as_str()
            .unwrap()
            .contains("scope: 1 root, 2 files"));
    }

    #[test]
    fn header_leaves_other_building_categories_visible_at_the_end() {
        let mut payloads = fresh_payloads_for_all_categories();
        for category in [InspectCategory::DeadCode, InspectCategory::Duplicates] {
            payloads.insert(
                category,
                serde_json::json!({
                    "unavailable": true, "complete": false, "building": {"state": "building"},
                    "gaps": [{"kind": "analysis_incomplete", "reason": "cold build still running"}]
                }),
            );
        }
        let response = header_response(&payloads, &Sections::all());
        assert_header(
            &response,
            "PARTIAL: Dead code: still building. Retry in about a minute. 1 more gap at the end.",
            false,
        );
        assert_eq!(response.data["gaps"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn header_ranks_diagnostics_ahead_of_incomplete_categories_in_any_section() {
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(InspectCategory::DeadCode, serde_json::json!({
            "unavailable": true, "complete": false, "building": {"state": "building"},
            "gaps": [{"kind": "analysis_incomplete", "reason": "dead code projection still building"}]
        }));
        payloads.insert(
            InspectCategory::Diagnostics,
            uncovered_diagnostics_payload(),
        );
        for sections in [Sections::summary_only(), Sections::all()] {
            let response = header_response(&payloads, &sections);
            assert_header(&response, "PARTIAL: TypeScript wasn't checked for errors (no TypeScript language server is installed). 2 more gaps at the end.", false);
            let text = response.data["text"].as_str().unwrap();
            let (_, gaps) = text.split_once("Not checked:\n").unwrap();
            assert!(gaps.contains("- JavaScript/JSON lint: 4 files; the checker gave no answer. Retry in about a minute."), "{text}");
            assert!(
                gaps.contains("- Dead code: still building. Retry in about a minute."),
                "{text}"
            );
        }
    }

    #[test]
    fn header_each_incomplete_category_sets_complete_false_without_gaps() {
        for category in InspectCategory::active() {
            let mut payloads = fresh_payloads_for_all_categories();
            payloads.get_mut(category).unwrap()["complete"] = serde_json::json!(false);
            let response = header_response(&payloads, &Sections::summary_only());
            let text = crate::subc_format::format_inspect_for_test(&response);
            assert_eq!(response.data["complete"], false, "{category:?}: {text}");
            assert_eq!(
                response.data["inspect_terminal"], "partial",
                "{category:?}: {text}"
            );
            assert!(text.starts_with("PARTIAL: "), "{category:?}: {text}");
            assert!(
                text.lines().next().unwrap().contains(
                    if *category == InspectCategory::Diagnostics {
                        "weren't checked for errors"
                    } else {
                        text_gaps::label(category.as_str())
                    }
                ),
                "{category:?}: {text}"
            );
            assert!(!response.data["gaps"].as_array().unwrap().is_empty());
        }
    }

    #[test]
    fn header_unavailable_callgraph_and_parse_failures_are_partial() {
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::DeadCode,
            serde_json::json!({
                "callgraph_available": false, "callgraph_unavailable_reason": "store not ready"
            }),
        );
        let response = header_response(&payloads, &Sections::summary_only());
        assert_header(
            &response,
            "PARTIAL: Dead code: no result for this project.",
            false,
        );
        payloads = fresh_payloads_for_all_categories();
        payloads.get_mut(&InspectCategory::UnusedExports).unwrap()["complete"] =
            serde_json::json!(false);
        payloads.get_mut(&InspectCategory::UnusedExports).unwrap()["parse_errors"] =
            serde_json::json!([{"file": "a.ts", "reason": "parse failed"}]);
        let response = header_response(&payloads, &Sections::summary_only());
        assert_header(
            &response,
            "PARTIAL: Unused exports: 1 file couldn't be parsed.",
            false,
        );
        assert!(response.data["text"]
            .as_str()
            .unwrap()
            .contains("- Unused exports: 1 file couldn't be parsed."));
    }

    #[test]
    fn header_final_freshness_gap_is_partial_even_with_complete_categories() {
        let response = header_response(&fresh_payloads_for_all_categories(), &Sections::all());
        let mut payload = response.data;
        payload["complete"] = serde_json::json!(false);
        payload["gaps"] = serde_json::json!([{
            "kind": "stat_verification_incomplete", "reason": "file freshness verification exceeded the request budget; retry aft_inspect"
        }]);
        let response = build_inspect_terminal(
            "freshness-gap",
            &InspectPhaseLog::for_request("freshness-gap"),
            InspectTerminal::Fresh(payload, Sections::summary_only()),
        );
        assert_header(
            &response,
            "PARTIAL: Files: couldn't confirm the files are current. Retry.",
            false,
        );
    }

    pub(super) fn assert_no_banned_field(value: &Value) {
        if let Some(summary) = value["summary"].as_object() {
            let pending = summary
                .iter()
                .filter(|(_, payload)| payload["status"] == "pending")
                .map(|(category, _)| category.as_str())
                .collect::<Vec<_>>();
            let categories = value["scanner_state"].get("pending_categories");
            if pending.is_empty() {
                assert!(
                    categories.is_none(),
                    "non-pending response has pending_categories"
                );
            } else {
                assert_eq!(pending, vec!["dead_code"]);
                assert_eq!(categories, Some(&serde_json::json!(pending)));
            }
        }
        // These sentinels must never substitute for explicit completion and gaps.
        const BANNED_KEYS: &[&str] = &[
            "provisional",
            "provisional_counts",
            "stale_categories",
            "incomplete_categories",
            "scope_truncated",
            "servers_pending",
            "servers_not_installed",
            "files_without_server",
            "failed_categories",
        ];

        match value {
            Value::Array(values) => {
                for value in values {
                    assert_no_banned_field(value);
                }
            }
            Value::Object(fields) => {
                for (key, value) in fields {
                    assert!(
                        !BANNED_KEYS.contains(&key.as_str()),
                        "banned inspect field {key} leaked into {value}"
                    );
                    assert!(key != "stale", "stale sentinel leaked into {value}");
                    if key == "server_ran" {
                        assert_ne!(
                            value.as_bool(),
                            Some(false),
                            "unrun server leaked into payload"
                        );
                    }
                    if key == "status" {
                        if value == "pending" {
                            assert!(
                                matches!(
                                    fields.get("reason").and_then(Value::as_str),
                                    Some("callgraph_building" | "dead_code_building")
                                ),
                                "a pending result names what it waits for: {value}"
                            );
                            assert_eq!(fields.get("complete"), Some(&Value::Bool(false)));
                            assert!(!fields.contains_key("count"));
                        }
                        assert!(
                            !matches!(value.as_str(), Some("stale" | "failed")),
                            "partial category status leaked into payload: {value}"
                        );
                    }
                    if key == "complete" {
                        assert!(
                            value.is_boolean(),
                            "completion must be an explicit boolean: {value}"
                        );
                    }
                    assert_no_banned_field(value);
                }
            }
            _ => {}
        }
    }

    #[test]
    fn fresh_payload_is_recursive_banned_field_free_and_top_k_only_caps_rows() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let payload = build_inspect_payload(
            &snapshot(),
            &fresh_payloads_for_all_categories(),
            &Sections::all(),
            1,
            &ctx,
            None,
        );

        // These containers are the minimum top-level fields required in the
        // payload; the recursive walk still checks every descendant.
        for container in ["scanner_state", "summary", "details"] {
            assert!(
                payload.get(container).is_some(),
                "missing {container}: {payload}"
            );
        }
        assert_no_banned_field(&payload);
        assert_eq!(payload["summary"]["diagnostics"]["errors"], 2);
        assert_eq!(
            payload["details"]["diagnostics"].as_array().map(Vec::len),
            Some(1)
        );
        assert!(payload.get("topK").is_none());
        assert!(payload.get("top_k").is_none());
    }

    #[test]
    fn payload_contract_only_allows_pending_categories_for_pending_outcomes() {
        let mut value = serde_json::json!({
            "summary": {"dead_code": {"count": 0, "complete": true}}, "scanner_state": {},
        });
        assert_no_banned_field(&value);
        value["scanner_state"]["pending_categories"] = serde_json::json!(["dead_code"]);
        assert!(std::panic::catch_unwind(|| assert_no_banned_field(&value)).is_err());
        value["summary"]["dead_code"] = serde_json::json!({
            "status": "pending", "reason": "callgraph_building", "complete": false,
        });
        assert_no_banned_field(&value);
        value["scanner_state"]["pending_categories"] = serde_json::json!(["unused_exports"]);
        assert!(std::panic::catch_unwind(|| assert_no_banned_field(&value)).is_err());
    }

    #[test]
    fn offset_applies_independently_to_all_detail_lists() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let rows = (0..4).map(|i| serde_json::json!({"file": format!("src/f{i}.ts"), "symbol": format!("f{i}"), "line": i+1}))
            .collect::<Vec<_>>();
        let payloads = InspectCategory::active()
            .iter()
            .map(|category| {
                (
                    *category,
                    serde_json::json!({
                        "count": 4, "items": rows, "generated_items": rows, "generated_count": 4,
                        "test_only_items": rows, "test_only_count": 4,
                    }),
                )
            })
            .collect();
        let page = build_inspect_payload_with_offset(
            &snapshot(),
            &payloads,
            &Sections::all(),
            2,
            2,
            &ctx,
            None,
            None,
        );
        let details = page["details"].as_object().unwrap();
        let mut lists = 0;
        for (key, value) in details
            .iter()
            .filter(|(key, _)| key.ends_with("_list_envelope"))
        {
            let list_key = key.strip_suffix("_list_envelope").unwrap();
            assert_eq!(details[list_key], serde_json::json!(rows[2..]));
            assert_eq!(value["offset"], 2);
            assert_eq!(value["next_offset"], Value::Null);
            assert_eq!(value["total"]["value"], 4);
            assert_eq!(value["reasons"], serde_json::json!([]));
            lists += 1;
        }
        assert!(lists >= 9, "only {lists} independent lists checked");
        for invalid in [
            serde_json::json!(-1),
            serde_json::json!(1.5),
            serde_json::json!("2"),
        ] {
            assert!(parse_offset(&serde_json::json!({"offset": invalid})).is_err());
        }
    }

    #[test]
    fn inspect_metrics_symbol_gap_is_incomplete_in_summary_and_details() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Metrics,
            serde_json::json!({
                "files": 1, "symbols": 0, "loc": 2,
                "symbols_complete": false, "symbols_counted_files": 0,
                "skipped_files": [{"file": "src/app.ts", "reason": "analysis did not finish"}],
                "skipped_files_count": 1,
            }),
        );
        let payload =
            build_inspect_payload(&snapshot(), &payloads, &Sections::all(), 20, &ctx, None);

        assert_eq!(payload["complete"], false, "{payload:#}");
        let text = payload["text"].as_str().unwrap();
        assert!(
            text.starts_with("PARTIAL: Metrics: 1 file couldn't be read."),
            "{text}"
        );
        for shape in ["summary", "details"] {
            let metrics = &payload[shape]["metrics"];
            assert_eq!(metrics["loc"], 2);
            assert_eq!(metrics["complete"], false);
            assert_eq!(metrics["symbols_complete"], false);
            assert_eq!(metrics["symbols_counted_files"], 0);
            assert_eq!(metrics["skipped_files"][0]["file"], "src/app.ts");
            assert_eq!(metrics["gaps"][0]["kind"], "analysis_incomplete");
        }
    }

    #[test]
    fn scoped_inspect_file_accounting_survives_unfinished_metrics() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(InspectCategory::Metrics, serde_json::json!({
            "unavailable": true, "complete": false, "gaps": [{"kind": "analysis_incomplete", "reason": "metrics still scanning"}]
        }));
        payloads.get_mut(&InspectCategory::Diagnostics).unwrap()["coverage"] = serde_json::json!({
            "files": 606, "authoritative": 606, "examined": 606, "not_examined": 0
        });
        let payload = build_inspect_payload(
            &snapshot(),
            &payloads,
            &Sections::all(),
            20,
            &ctx,
            Some((&[PathBuf::from("/repo/packages")], 606, true)),
        );
        assert_eq!(payload["scope_files"], 606, "{payload:#}");
        assert!(
            payload.get("no_files_matched_scope").is_none(),
            "{payload:#}"
        );
        let text = payload["text"].as_str().unwrap();
        assert!(text.contains("\nscope: 1 root, 606 files\n"), "{text}");
        assert!(text.contains("606 of 606 scoped files"), "{text}");
    }

    #[test]
    fn scoped_inspect_file_accounting_survives_no_diagnostics_sweep() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(InspectCategory::Metrics, serde_json::json!({
            "unavailable": true, "complete": false, "gaps": [{"kind": "analysis_incomplete", "reason": "metrics still scanning"}]
        }));
        // Neither producer has a count; the selected corpus is inventoried
        // separately without opening documents or waiting for scanner results.
        payloads.insert(
            InspectCategory::Diagnostics,
            serde_json::json!({"status": "not_requested"}),
        );
        let payload = build_inspect_payload(
            &snapshot(),
            &payloads,
            &Sections::all(),
            20,
            &ctx,
            Some((&[PathBuf::from("/repo/src")], 1, true)),
        );
        assert_eq!(payload["scope_files"], 1, "{payload:#}");
        assert!(
            payload.get("no_files_matched_scope").is_none(),
            "{payload:#}"
        );
        assert!(payload["text"]
            .as_str()
            .unwrap()
            .contains("scope: 1 root, 1 file"));
    }

    #[test]
    fn scoped_named_inspect_sections_do_not_report_an_unrequested_partial_check() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Complexity,
            serde_json::json!({"complete": false, "count": 0, "gaps": [
                {"kind": "analysis_incomplete", "reason": "complexity scan did not finish"}
            ]}),
        );
        let roots = [PathBuf::from("/repo/src")];
        let scope = Some((roots.as_slice(), 1, true));
        let named =
            parse_sections(Some(&serde_json::json!(["dead_code", "unused_exports"]))).unwrap();
        let payload = build_inspect_payload(&snapshot(), &payloads, &named, 20, &ctx, scope);
        assert_eq!(payload["complete"], true, "{payload:#}");
        assert!(payload.get("gaps").is_none(), "{payload:#}");
        assert!(
            payload["summary"].get("complexity").is_none(),
            "{payload:#}"
        );
        let text = payload["text"].as_str().unwrap();
        assert!(
            text.starts_with("FRESH\n") && !text.contains("Complexity"),
            "{text}"
        );

        for (sections, scope) in [
            (&Sections::summary_only(), scope),
            (&Sections::all(), scope),
            (&named, None),
        ] {
            let payload = build_inspect_payload(&snapshot(), &payloads, sections, 20, &ctx, scope);
            assert_eq!(payload["complete"], false, "{payload:#}");
            assert_eq!(
                payload["summary"]["complexity"]["complete"], false,
                "{payload:#}"
            );
            assert_eq!(
                payload["gaps"][0]["categories"],
                serde_json::json!(["complexity"])
            );
            assert!(
                payload["text"].as_str().unwrap().starts_with("PARTIAL:"),
                "{payload:#}"
            );
        }
    }

    #[test]
    fn nonfresh_outcomes_cannot_reach_the_payload_emitter() {
        let outcomes = InspectCategory::active()
            .iter()
            .copied()
            .map(|category| {
                let outcome = if category == InspectCategory::Diagnostics {
                    JobOutcome::pending(true)
                } else {
                    JobOutcome::Fresh {
                        payload: serde_json::json!({}),
                    }
                };
                (category, outcome)
            })
            .collect();

        assert!(fresh_payloads(&outcomes, InspectCategory::active()).is_err());
    }

    #[test]
    fn pending_wait_detail_keeps_the_category_prefix_stable() {
        use crate::inspect::job::PendingWaitCause;

        let cases = [
            (
                PendingWaitCause::WaiterDropped,
                "metrics did not complete (waiter dropped without outcome after 1.8s; budget 120s)",
            ),
            (
                PendingWaitCause::ResultChannelDisconnected,
                "metrics did not complete (result channel disconnected after 1.8s; budget 120s)",
            ),
            (
                PendingWaitCause::DeadlineElapsed,
                "metrics did not complete (deadline elapsed after 1.8s; budget 120s)",
            ),
        ];

        for (cause, expected) in cases {
            let outcomes = InspectCategory::active()
                .iter()
                .copied()
                .map(|category| {
                    let outcome = if category == InspectCategory::Metrics {
                        JobOutcome::pending_wait(
                            true,
                            cause,
                            Duration::from_millis(1_800),
                            Duration::from_secs(120),
                        )
                    } else {
                        JobOutcome::Fresh {
                            payload: serde_json::json!({}),
                        }
                    };
                    (category, outcome)
                })
                .collect();

            assert_eq!(
                fresh_payloads(&outcomes, InspectCategory::active())
                    .expect_err("pending metrics must fail freshness"),
                expected
            );
        }
    }

    #[test]
    fn build_inspect_payload_four_capped_lists_produces_four_sibling_envelopes_and_r10_trailers() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );

        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::DeadCode,
            serde_json::json!({
                "count": 4,
                "generated_count": 3,
                "test_only_count": 3,
                "items": [
                    { "file": "src/a.rs", "symbol": "alpha" },
                    { "file": "src/b.rs", "symbol": "beta" },
                    { "file": "src/c.rs", "symbol": "gamma" },
                    { "file": "src/d.rs", "symbol": "delta" },
                ],
                "generated_items": [
                    { "file": "src/gen_a.rs", "symbol": "gen_one" },
                    { "file": "src/gen_b.rs", "symbol": "gen_two" },
                    { "file": "src/gen_c.rs", "symbol": "gen_three" },
                ],
                "test_only_items": [
                    { "file": "src/test_a.rs", "symbol": "t_one", "used_by": ["tests/test_a.rs"] },
                    { "file": "src/test_b.rs", "symbol": "t_two", "used_by": ["tests/test_b.rs"] },
                    { "file": "src/test_c.rs", "symbol": "t_three", "used_by": ["tests/test_c.rs"] },
                ],
            }),
        );
        payloads.insert(
            InspectCategory::Diagnostics,
            serde_json::json!({
                "errors": 4,
                "warnings": 0,
                "info": 0,
                "hints": 0,
                "items": [
                    { "file": "src/diag_a.rs", "line": 10, "column": 5, "severity": "error", "message": "syntax error", "source": "rustc" },
                    { "file": "src/diag_b.rs", "line": 20, "column": 8, "severity": "error", "message": "missing type", "source": "rustc" },
                    { "file": "src/diag_c.rs", "line": 30, "column": 2, "severity": "error", "message": "unresolved name", "source": "rustc" },
                    { "file": "src/diag_d.rs", "line": 40, "column": 1, "severity": "error", "message": "borrow error", "source": "rustc" },
                ],
            }),
        );

        let sections = Sections {
            detail_categories: [InspectCategory::DeadCode].into_iter().collect(),
        };
        let payload = build_inspect_payload(&snapshot(), &payloads, &sections, 2, &ctx, None);

        let details = payload["details"].as_object().expect("details object");
        assert_eq!(details["dead_code"].as_array().map(Vec::len), Some(2));
        assert_eq!(
            details["dead_code_generated"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(
            details["dead_code_test_only"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(details["diagnostics"].as_array().map(Vec::len), Some(2));

        // Exactly four sibling envelopes with derivable keys
        let envelope_keys: Vec<&String> = details
            .keys()
            .filter(|k| k.ends_with("_list_envelope"))
            .collect();
        assert_eq!(
            envelope_keys.len(),
            4,
            "must have 4 envelopes: {envelope_keys:?}"
        );
        assert!(details.contains_key("dead_code_list_envelope"));
        assert!(details.contains_key("dead_code_generated_list_envelope"));
        assert!(details.contains_key("dead_code_test_only_list_envelope"));
        assert!(details.contains_key("diagnostics_list_envelope"));

        assert_eq!(details["dead_code_list_envelope"]["shown"], 2);
        assert_eq!(details["dead_code_list_envelope"]["total"]["value"], 4);
        assert_eq!(details["dead_code_generated_list_envelope"]["shown"], 2);
        assert_eq!(
            details["dead_code_generated_list_envelope"]["total"]["value"],
            3
        );
        assert_eq!(details["dead_code_test_only_list_envelope"]["shown"], 2);
        assert_eq!(
            details["dead_code_test_only_list_envelope"]["total"]["value"],
            3
        );
        assert_eq!(details["diagnostics_list_envelope"]["shown"], 2);
        assert_eq!(details["diagnostics_list_envelope"]["total"]["value"], 4);

        let text = payload["text"].as_str().expect("text");
        let trailers: Vec<&str> = text
            .lines()
            .filter(|line| line.starts_with("shown ") && line.contains(" items (cap)"))
            .collect();
        assert_eq!(
            trailers.len(),
            4,
            "must render exactly four trailers: {text}"
        );

        // Verify that trailers are placed directly after their corresponding truncated sections in formatted output.
        assert!(text.contains("  src/b.rs::beta\nshown 2 of 4 items (cap) · narrow: topK, scope, sections\n  generated: 3:"));
        assert!(text.contains("    src/gen_b.rs::gen_two\nshown 2 of 3 items (cap) · narrow: topK, scope, sections\n  test-only usage: 3:"));
        assert!(text.contains("    src/test_b.rs::t_two — used by tests/test_b.rs\nshown 2 of 3 items (cap) · narrow: topK, scope, sections"));
        assert!(text.contains("- src/diag_b.rs:20:8 error missing type [rustc]\nshown 2 of 4 items (cap) · narrow: topK, scope, sections"));
        assert!(
            text.find("- src/diag_b.rs:20:8").unwrap() < text.find("Dead code:").unwrap(),
            "{text}"
        );
    }

    #[test]
    fn build_inspect_payload_empty_capped_list_renders_heading_then_trailer() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );

        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::DeadCode,
            serde_json::json!({
                "count": 3,
                "generated_count": 2,
                "test_only_count": 2,
                "items": [
                    { "file": "src/a.rs", "symbol": "alpha" },
                    { "file": "src/b.rs", "symbol": "beta" },
                    { "file": "src/c.rs", "symbol": "gamma" },
                ],
                "generated_items": [
                    { "file": "src/gen_a.rs", "symbol": "gen_one" },
                    { "file": "src/gen_b.rs", "symbol": "gen_two" },
                ],
                "test_only_items": [
                    { "file": "src/test_a.rs", "symbol": "t_one", "used_by": ["tests/test_a.rs"] },
                    { "file": "src/test_b.rs", "symbol": "t_two", "used_by": ["tests/test_b.rs"] },
                ],
            }),
        );
        payloads.insert(
            InspectCategory::Diagnostics,
            serde_json::json!({
                "errors": 2,
                "warnings": 0,
                "info": 0,
                "hints": 0,
                "items": [
                    { "file": "src/diag_a.rs", "line": 10, "column": 5, "severity": "error", "message": "syntax error", "source": "rustc" },
                    { "file": "src/diag_b.rs", "line": 20, "column": 8, "severity": "error", "message": "missing type", "source": "rustc" },
                ],
            }),
        );

        let sections = Sections {
            detail_categories: [InspectCategory::DeadCode].into_iter().collect(),
        };
        let payload = build_inspect_payload(&snapshot(), &payloads, &sections, 0, &ctx, None);

        let details = payload["details"].as_object().expect("details object");
        assert_eq!(details["dead_code"].as_array().map(Vec::len), Some(0));
        assert_eq!(
            details["dead_code_generated"].as_array().map(Vec::len),
            Some(0)
        );
        assert_eq!(
            details["dead_code_test_only"].as_array().map(Vec::len),
            Some(0)
        );
        assert_eq!(details["diagnostics"].as_array().map(Vec::len), Some(0));

        let text = payload["text"].as_str().expect("text");
        assert!(text.contains("Dead code: 3 (generated: 2):\nshown 0 of 3 items (cap) · narrow: topK, scope, sections"));
        assert!(text
            .contains("  generated: 2:\nshown 0 of 2 items (cap) · narrow: topK, scope, sections"));
        assert!(text.contains(
            "  test-only usage: 2:\nshown 0 of 2 items (cap) · narrow: topK, scope, sections"
        ));
        assert!(text.contains(
            "diagnostics details:\nshown 0 of 2 items (cap) · narrow: topK, scope, sections"
        ));
    }

    /// Diagnostics payload for a scoped request where no producer analyzed any
    /// of the scoped files: eight TypeScript files whose server binary is
    /// missing and four Biome files the running server never reported on.
    fn uncovered_diagnostics_payload() -> Value {
        let missing = "typescript-language-server is unavailable; no node_modules in web: \
                       the project's dependencies are not installed; run your package \
                       manager's install";
        let unreported = "running, but has not reported on these files";
        let mut gaps = vec![serde_json::json!({
            "kind": "failed_producer",
            "producer": "typescript",
            "reason": missing,
        })];
        for index in 0..8 {
            gaps.push(serde_json::json!({
                "kind": "uncovered_file",
                "file": format!("web/src/file_{index:02}.ts"),
                "reason": "no LSP producer has a current diagnostic report for this file",
                "cause": { "producer": "typescript", "root": "web", "reason": missing },
            }));
        }
        for index in 0..4 {
            gaps.push(serde_json::json!({
                "kind": "uncovered_file",
                "file": format!("tools/lint_{index}.ts"),
                "reason": "no LSP producer has a current diagnostic report for this file",
                "cause": { "producer": "biome", "root": "tools", "reason": unreported },
            }));
        }
        serde_json::json!({
            "errors": null,
            "warnings": null,
            "info": null,
            "hints": null,
            "items": [],
            "by_producer": {},
            "complete": false,
            "gaps": gaps,
        })
    }

    #[test]
    fn uncovered_diagnostic_files_roll_up_by_cause_and_list_at_most_top_k_paths() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Diagnostics,
            uncovered_diagnostics_payload(),
        );
        let roots = [PathBuf::from("/repo/web"), PathBuf::from("/repo/tools")];
        let payload = build_inspect_payload(
            &snapshot(),
            &payloads,
            &Sections::summary_only(),
            5,
            &ctx,
            Some((&roots, 12, true)),
        );
        let text = payload["text"].as_str().expect("text");

        assert!(text.starts_with("PARTIAL: TypeScript wasn't checked for errors (no TypeScript language server is installed). 1 more gap at the end."), "{text}");
        assert!(
            text.contains(
                "- TypeScript errors: 8 files; no TypeScript language server is installed."
            ),
            "{text}"
        );
        assert!(text.contains("- JavaScript/JSON lint: 4 files; the checker gave no answer. Retry in about a minute."), "{text}");
        assert!(!text.contains("web/src/file_00.ts"), "{text}");
        let detailed = build_inspect_payload(
            &snapshot(),
            &payloads,
            &Sections::all(),
            5,
            &ctx,
            Some((&roots, 12, true)),
        );
        let text = detailed["text"].as_str().unwrap();
        let listed = text
            .lines()
            .filter(|line| line.starts_with("  web/") || line.starts_with("  tools/"))
            .count();
        assert_eq!(listed, 5, "{text}");
        assert!(
            text.contains(
                "  web/src/file_04.ts\nshown 5 of 12 items (cap) · narrow: topK, scope, sections"
            ),
            "{text}"
        );

        // The structured gaps share the affected-file page. Counts and causes
        // still describe all files, including those outside the page.
        for reply in [&payload, &detailed] {
            for gaps in [&reply["gaps"], &reply["summary"]["diagnostics"]["gaps"]] {
                let uncovered: Vec<_> = gaps
                    .as_array()
                    .expect("gaps")
                    .iter()
                    .filter(|gap| gap["kind"] == "uncovered_file")
                    .map(|gap| &gap["file"])
                    .collect();
                let paths: Vec<_> = reply["details"]["diagnostics_uncovered_files"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .collect();
                assert_eq!(uncovered, paths);
            }
        }
        assert_eq!(payload["complete"], false);
        assert_eq!(payload["summary"]["diagnostics"]["complete"], false);
        assert_eq!(
            payload["details"]["diagnostics_uncovered_files"]
                .as_array()
                .map(Vec::len),
            Some(5)
        );
        assert_eq!(
            payload["details"]["diagnostics_uncovered_files_list_envelope"]["total"]["value"],
            12
        );
        assert_eq!(
            payload["summary"]["diagnostics"]["uncovered_file_groups"],
            serde_json::json!([
                {
                    "producer": "typescript",
                    "root": "web",
                    "reason": "typescript-language-server is unavailable; no node_modules in web: the project's dependencies are not installed; run your package manager's install",
                    "files": 8,
                },
                {
                    "producer": "biome",
                    "root": "tools",
                    "reason": "running, but has not reported on these files",
                    "files": 4,
                },
            ])
        );
    }

    /// Findings withheld from a category's count because they live in test
    /// trees or fixtures are still reported, as a clause on that category's
    /// summary line.
    #[test]
    fn withheld_test_findings_are_counted_on_each_category_headline() {
        let summary = serde_json::json!({
            "dead_code": {"count": 865, "excluded_test_count": 2940, "excluded_test_files": 21},
            "unused_exports": {"count": 0, "excluded_test_count": 0, "excluded_test_files": 0},
            "duplicates": {"count": 0, "excluded_test_count": 3, "excluded_test_files": 1},
            "todos": {"count": 0, "excluded_test_count": 4, "excluded_test_files": 2},
        });
        let text = render_inspect_text(
            summary.as_object().unwrap(),
            &Map::new(),
            None,
            &Sections::summary_only(),
        );
        let lines = text.lines().collect::<Vec<_>>();
        assert!(
            lines.contains(&"Dead code: 865 · excluded 2,940 in 21 test/fixture files (pass includeTests to see them):"),
            "{text}"
        );
        assert!(lines.contains(&"Unused exports: 0"), "{text}");
        assert!(
            lines.contains(&"Duplicates: 0 · excluded 3 in 1 test/fixture file (pass includeTests to see them)"),
            "{text}"
        );
        assert!(
            lines.contains(
                &"TODOs: 0 · excluded 4 in 2 test/fixture files (pass includeTests to see them)"
            ),
            "{text}"
        );
    }

    /// A scanner that did not finish within the inspect wait budget is named
    /// on its incomplete line, instead of the generic "unknown producer".
    #[test]
    fn unfinished_scanner_gap_names_its_scanner() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Todos,
            serde_json::json!({
                "unavailable": true, "complete": false,
                "gaps": [{"kind": "analysis_incomplete", "producer": "todos scanner",
                    "reason": "analysis did not finish within its wait budget; retry aft_inspect"}]
            }),
        );
        let payload = build_inspect_payload(
            &snapshot(),
            &payloads,
            &Sections::summary_only(),
            5,
            &ctx,
            None,
        );
        let text = payload["text"].as_str().expect("text");
        assert!(
            text.contains("- TODOs: didn't finish this time. Retry."),
            "{text}"
        );
        assert!(!text.contains("unknown producer"), "{text}");
    }

    #[test]
    fn runtime_notes_that_differ_only_by_path_collapse_to_one_line() {
        let notes = [
            "TypeScript 5.9.3: project installation (/r/a/node_modules/typescript/lib/tsserver.js)",
            "TypeScript 5.9.3: project installation (/r/b/node_modules/typescript/lib/tsserver.js)",
            "TypeScript 5.9.3: project installation (/r/c/node_modules/typescript/lib/tsserver.js)",
            "TypeScript 5.4.0: project installation (/r/d/node_modules/typescript/lib/tsserver.js)",
            "rust-analyzer warning: proc macros unavailable",
        ]
        .map(String::from);
        assert_eq!(
            collapse_runtime_notes(&notes),
            vec![
                "TypeScript 5.9.3: project installation ×3 (first: /r/a/node_modules/typescript/lib/tsserver.js)",
                "TypeScript 5.4.0: project installation (/r/d/node_modules/typescript/lib/tsserver.js)",
                "rust-analyzer warning: proc macros unavailable",
            ]
        );
    }

    #[test]
    fn inspect_noise_single_project_typescript_note_is_omitted() {
        let ordinary =
            "TypeScript 5.9.3: project installation (/r/node_modules/typescript/lib/tsserver.js)"
                .to_string();
        let mut payload = serde_json::json!({"text": "FRESH\ndiagnostics: 0 errors, 0 warnings, 0 info, 0 hints"});
        append_inspect_runtime_notes(&mut payload, std::slice::from_ref(&ordinary));
        assert_eq!(
            payload["text"],
            "FRESH\ndiagnostics: 0 errors, 0 warnings, 0 info, 0 hints"
        );
        assert!(collapse_runtime_notes(&[ordinary.clone(), ordinary]).is_empty());
        let native = "TypeScript 7.0.2: native language server (project installation) (/r/node_modules/@typescript/typescript-darwin-arm64/lib/tsc)".to_string();
        assert!(collapse_runtime_notes(&[native]).is_empty());
    }

    #[test]
    fn inspect_noise_actionable_typescript_notes_are_retained() {
        let notes = [
            "TypeScript 5.9.3: project installation (/r/a/lib/tsserver.js)",
            "TypeScript 5.9.3: project installation (/r/b/lib/tsserver.js)",
        ]
        .map(String::from);
        assert_eq!(
            collapse_runtime_notes(&notes),
            vec!["TypeScript 5.9.3: project installation ×2 (first: /r/a/lib/tsserver.js)"]
        );
        for note in [
            "TypeScript 5.9.3: AFT cache fallback; not the project's pinned TypeScript (/cache/lib/tsserver.js)",
            "TypeScript: server-managed SDK resolution (version not reported by AFT)",
            "TypeScript: explicit tsserver.path override (version managed by configuration)",
            "TypeScript unknown: project installation (/r/lib/tsserver.js)",
            "TypeScript 5.9.3: version mismatch (expected 5.4.0)",
            "rust-analyzer warning: proc macros unavailable",
        ] {
            assert_eq!(collapse_runtime_notes(&[note.to_string()]), vec![note]);
        }
    }

    #[test]
    fn daemon_noise_renderer_golden() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let clean =
            serde_json::json!({"errors": 0, "warnings": 0, "info": 0, "hints": 0, "items": []});
        let ordinary = "TypeScript 5.9.3: project installation (/repo/node_modules/typescript/lib/tsserver.js)";
        let scenarios = [
            ("single-project-sdk", clean.clone(), vec![ordinary]),
            ("multiple-sdks", clean.clone(), vec![ordinary, "TypeScript 5.4.0: project installation (/repo/web/node_modules/typescript/lib/tsserver.js)"]),
            ("fallback-sdk", clean, vec!["TypeScript 5.9.3: AFT cache fallback; not the project's pinned TypeScript (/cache/typescript/lib/tsserver.js)"]),
            ("missing-docker-server", serde_json::json!({
                "complete": false, "errors": null, "warnings": null, "info": null, "hints": null,
                "items": [], "by_producer": {}, "gaps": [{"kind": "failed_producer", "producer": "dockerfile", "root": ".",
                    "reason": "docker-langserver is unavailable. Dockerfile diagnostics are unavailable. Ask the person to set up the Dockerfile language server.",
                    "affected_files": ["images/app.dockerfile", "images/base.dockerfile"]
                }]
            }), vec![]),
        ];
        let rendered = scenarios.into_iter().map(|(name, diagnostics, notes)| {
            let mut payloads = fresh_payloads_for_all_categories();
            payloads.insert(InspectCategory::Diagnostics, diagnostics);
            let mut payload = build_inspect_payload(&snapshot(), &payloads, &Sections::summary_only(), 1, &ctx, None);
            append_inspect_runtime_notes(&mut payload, &notes.into_iter().map(String::from).collect::<Vec<_>>());
            let log = InspectPhaseLog::default();
            let response = build_inspect_terminal(name, &log, InspectTerminal::Fresh(payload, Sections::summary_only()));
            serde_json::json!({"name": name, "inspect_terminal": response.data["inspect_terminal"],
                "text": crate::subc_format::format_inspect_for_test(&response)})
        }).collect::<Vec<_>>();
        let path = Path::new(crate::test_support::manifest_dir())
            .join("../aft/tests/fixtures/inspect/noise-renderer.json");
        let actual = serde_json::to_string_pretty(&rendered).unwrap() + "\n";
        if std::env::var_os("UPDATE_INSPECT_NOISE_GOLDEN").is_some() {
            std::fs::write(&path, &actual).unwrap();
        }
        assert_eq!(actual, std::fs::read_to_string(path).unwrap());
    }

    /// A producer whose workspace failed to load (rust-analyzer run with
    /// `--locked` over a stale Cargo.lock) leaves the one scoped file without
    /// diagnostics. Text shows the short cause, and structured readers keep
    /// the full cargo error. Coverage cannot read as success.
    #[test]
    fn failed_producer_error_renders_once_and_coverage_counts_authoritative_files() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let cargo_error =
            "Failed to read Cargo metadata with dependencies for `/repo/Cargo.toml`: \
            `cargo metadata` exited with an error:\n\nerror: cannot update the lock file \
            /tmp/rust-analyzer1-0/Cargo.lock because --locked was passed to prevent this";
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Diagnostics,
            serde_json::json!({
                "errors": null,
                "warnings": null,
                "info": null,
                "hints": null,
                "items": [],
                "by_producer": {},
                "complete": false,
                "gaps": [
                    { "kind": "failed_producer", "producer": "rust", "root": ".", "reason": cargo_error },
                    {
                        "kind": "uncovered_file",
                        "file": "src/lib.rs",
                        "reason": "no LSP producer has a current diagnostic report for this file",
                        "cause": { "producer": "rust", "root": ".", "reason": cargo_error },
                    },
                ],
                "coverage": {
                    "files": 1,
                    "examined": 1,
                    "authoritative": 0,
                    "not_examined": 0,
                    "file_cap": 200,
                },
            }),
        );
        let roots = [PathBuf::from("/repo/src/lib.rs")];
        let payload = build_inspect_payload(
            &snapshot(),
            &payloads,
            &Sections::summary_only(),
            5,
            &ctx,
            Some((&roots, 1, true)),
        );
        let text = payload["text"].as_str().expect("text");

        assert!(!text.contains("--locked was passed"), "{text}");
        assert_eq!(text.lines().filter(|line| *line == "- Rust errors: 1 file; the checker couldn't load the project (Cargo.lock needs updating).").count(), 1, "{text}");
        assert!(!text.contains("Diagnostics: checked"), "{text}");
        // The structured gap keeps the full reason for programmatic readers.
        assert_eq!(
            payload["summary"]["diagnostics"]["uncovered_file_groups"][0]["reason"],
            cargo_error
        );
    }

    #[test]
    fn uncovered_diagnostic_files_within_top_k_render_without_a_trailer() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );
        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::Diagnostics,
            uncovered_diagnostics_payload(),
        );
        let payload =
            build_inspect_payload(&snapshot(), &payloads, &Sections::all(), 20, &ctx, None);
        let text = payload["text"].as_str().expect("text");
        assert!(!text.contains("(cap)"), "{text}");
        assert!(
            text.ends_with("  tools/lint_3.ts") || text.contains("  tools/lint_3.ts\n"),
            "{text}"
        );
        assert_eq!(
            payload["details"]["diagnostics_uncovered_files_list_envelope"]["next_offset"],
            Value::Null
        );
    }

    #[test]
    fn build_inspect_payload_uncapped_renders_no_trailers_and_serializes_final_envelopes() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Default::default(),
        );

        let mut payloads = fresh_payloads_for_all_categories();
        payloads.insert(
            InspectCategory::DeadCode,
            serde_json::json!({
                "count": 1,
                "items": [{ "file": "src/a.rs", "symbol": "alpha" }],
            }),
        );
        payloads.insert(
            InspectCategory::Diagnostics,
            serde_json::json!({
                "errors": 1,
                "warnings": 0,
                "info": 0,
                "hints": 0,
                "items": [
                    { "file": "src/diag_a.rs", "line": 10, "column": 5, "severity": "error", "message": "syntax error", "source": "rustc" },
                ],
            }),
        );

        let sections = Sections {
            detail_categories: [InspectCategory::DeadCode].into_iter().collect(),
        };
        let payload = build_inspect_payload(&snapshot(), &payloads, &sections, 10, &ctx, None);

        let details = payload["details"].as_object().expect("details object");
        let envelope_keys: Vec<&String> = details
            .keys()
            .filter(|k| k.ends_with("_list_envelope"))
            .collect();
        assert_eq!(envelope_keys.len(), 2);
        for key in envelope_keys {
            assert_eq!(details[key]["next_offset"], Value::Null);
            assert_eq!(details[key]["reasons"], serde_json::json!([]));
        }

        let text = payload["text"].as_str().expect("text");
        assert!(
            !text.contains("(cap)"),
            "uncapped must have no trailer: {text}"
        );
    }
}

// A retry finishes here because unchanged files are proven current from stat
// evidence alone. Windows metadata can't prove that (a same-size rewrite can
// keep both timestamps), so Windows re-reads every file and a retry under the
// same one-read budget is honestly partial again.
#[cfg(all(test, not(windows)))]
mod inspect_freshness_progress_tests {
    use super::*;

    #[test]
    fn inspect_freshness_progress_retry_finishes_after_verification_budget_exhaustion() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let file = root.join("a.ts");
        std::fs::write(&file, "export const n = 1;\n").unwrap();
        let mut config = crate::config::Config {
            project_root: Some(root.clone()),
            storage_dir: Some(root.join("storage")),
            ..Default::default()
        };
        config.inspect.categories = serde_json::from_value(serde_json::json!({
            "diagnostics":true, "todos":false, "dead_code":false,
            "unused_exports":false, "duplicates":false, "cycles":false, "complexity":false,
        }))
        .unwrap();
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_harness(crate::harness::Harness::Opencode);
        ctx.lsp()
            .diagnostics_store_mut_for_test()
            .publish_with_kind(
                crate::lsp::registry::ServerKind::TypeScript(None),
                file.clone(),
                Vec::new(),
            );
        ctx.lsp().certify_diagnostic_content_for_test(&file);

        let inspect = || {
            let request: RawRequest = serde_json::from_value(serde_json::json!({
                "id":"freshness-retry", "command":"inspect",
                "params":{"scope":"a.ts", "sections":"diagnostics"}
            }))
            .unwrap();
            let phases = InspectPhaseLog::for_request(request.id.clone());
            let initial = capture_inspect_root_stats_until(&root, None).unwrap();
            let mut deadline = InspectRequestDeadline::for_request(&request, &ctx.config());
            // Charge one actual content read the remaining work budget. Both
            // attempts get the same allowance; stat-only reuse spends none.
            deadline.content_read_limit = Some(
                aft_engine::test_bridge::search_misc::lsp::document::CONTENT_HASH_READS
                    .with(|reads| reads.get() + 1),
            );
            // Seeded reports isolate verification from server startup and wire
            // timing, while exercising the normal scoped collection and fence.
            let mut response = handle_inspect_payload(
                &request,
                &ctx,
                None,
                false,
                false,
                &[],
                &[],
                &[],
                &[],
                false,
                Some(&phases),
                Some(deadline),
                Some(&initial),
                None,
                Vec::new(),
                None,
            );
            assert!(response.success, "{}", response.data);
            let verified = verify_response_stats(
                &mut response,
                &InspectStatScope::Project(&root),
                &initial,
                &phases,
                deadline,
                InspectCategory::active().iter().copied(),
            )
            .unwrap_or_else(|_| panic!("verification must preserve the collected payload"));
            let response = build_inspect_terminal(
                &request.id,
                &phases,
                InspectTerminal::Fresh(response.data, Sections::all()),
            );
            (verified, response)
        };

        let (verified, first) = inspect();
        assert!(
            !verified,
            "the first inspect must exhaust verification's budget"
        );
        assert_eq!(first.data["inspect_terminal"], "partial", "{}", first.data);
        assert!(
            first.data["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .any(|gap| gap["kind"] == "stat_verification_incomplete"),
            "{}",
            first.data
        );
        let (verified, second) = inspect();
        assert!(
            verified,
            "the retry must retain unchanged-file verification: {}",
            second.data
        );
        assert_eq!(second.data["complete"], true, "{}", second.data);
        assert_eq!(second.data["inspect_terminal"], "fresh", "{}", second.data);
    }
}

#[cfg(test)]
mod deferred_terminal_tests {
    use aft_engine::test_bridge::search_misc::inspect::{
        InspectBuilderState, InspectCacheTest as _, InspectManagerTest as _,
    };

    pub(super) fn checkpoint_worker_budget(
        request_id: &str,
        deadline: InspectRequestDeadline,
        io_budget: Option<crate::bounded_io::Budget>,
    ) -> (InspectRequestDeadline, Option<crate::bounded_io::Budget>) {
        let is_checkpoint_worker = DEFERRED_INSPECT_BODY_GATE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|gate| {
                matches!(gate.arrival, DeferredInspectGateArrival::Checkpoint(_))
                    && gate.request_id.as_deref().is_some_and(|id| {
                        id == request_id || id.strip_suffix(":inventory") == Some(request_id)
                    })
            });
        if !is_checkpoint_worker {
            return (deadline, io_budget);
        }

        // The checkpoint and cancellation end the worker's wait. Use a far-future
        // sentinel where the worker's census and I/O helpers require an Instant.
        const CHECKPOINT_WAIT: Duration = Duration::from_secs(24 * 60 * 60);
        let io_budget =
            crate::bounded_io::Budget::after(CHECKPOINT_WAIT).with_access_budget(CHECKPOINT_WAIT);
        let deadline = InspectRequestDeadline {
            terminal_at: io_budget.deadline,
            work_at: io_budget.deadline,
            checkpoint_worker: true,
            ..deadline
        };
        (deadline, Some(io_budget))
    }

    mod mixed_scope_deadline_tests {
        use super::*;

        const FILES: [&str; 3] = ["document/first.rs", "document/second.rs", "reader/tests.rs"];

        fn fixture(diagnostics: bool) -> (tempfile::TempDir, Arc<AppContext>, RawRequest) {
            let root = tempfile::tempdir().unwrap();
            for file in FILES {
                let path = root.path().join(file);
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, "fn sample() {}\n").unwrap();
            }
            let mut config = Config {
                project_root: Some(root.path().to_path_buf()),
                ..Config::default()
            };
            config.inspect.categories.diagnostics = diagnostics;
            let ctx = Arc::new(crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                config,
            ));
            ctx.set_harness(crate::harness::Harness::Opencode);
            // Keep diagnostics eligible, but don't start real servers to test
            // the reply sent before any diagnostic results are available.
            ctx.lsp().close_start_admission();
            // A direct inspect can reach the same checkpoint without sharing
            // the deferred request's timeout payload. Give each fixture its own gate ID.
            let fixture_id = root.path().file_name().unwrap().to_string_lossy();
            let mut req = inspect_request(&format!("inspect-timeout-mixed-scope-{fixture_id}"));
            req.params = serde_json::json!({
                "scope": ["document", "reader/tests.rs"], "sections": "diagnostics", "topK": 2,
            });
            (root, ctx, req)
        }

        fn outside_rust_checkout(req: &mut RawRequest) -> (tempfile::TempDir, PathBuf) {
            let checkout = tempfile::tempdir().unwrap();
            std::fs::write(
                checkout.path().join("Cargo.toml"),
                "[package]\nname = \"sibling\"\nversion = \"0.1.0\"\n",
            )
            .unwrap();
            let src = checkout.path().join("src");
            std::fs::create_dir(&src).unwrap();
            let file = src.join("lib.rs");
            std::fs::write(&file, "pub fn sibling() {}\n").unwrap();
            let file = crate::path_identity::canonicalize_normalized(&file);
            req.params["scope"] = serde_json::json!(file);
            (checkout, file)
        }

        fn cutoff(ctx: Arc<AppContext>, req: &RawRequest, after_inventory: bool) -> Value {
            let _serial = deferred_inspect_test_lock();
            let gate_id = if after_inventory {
                format!("{}:inventory", req.id)
            } else {
                req.id.clone()
            };
            let (reached, entered) = tokio::sync::oneshot::channel();
            let release = arm_deferred_inspect_gate(
                Some(gate_id.clone()),
                false,
                DeferredInspectGateArrival::Checkpoint(reached),
            );
            // Advance the reply clock to the cutoff only after the worker reaches the checkpoint.
            let start = Instant::now();
            let clock = Arc::new(Mutex::new(start));
            let now = Arc::clone(&clock);
            let wake = crate::response_finalize::DeferredResponseWake::default();
            let _wake = wake.install();
            let DispatchOutcome::Deferred(mut pending) = handle_inspect_deferred_with_clock(
                req,
                ctx.clone(),
                false,
                Some(start + Duration::from_millis(500)),
                None,
                move || *now.lock().unwrap(),
            ) else {
                panic!("inspect must defer");
            };
            let runtime = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            runtime.block_on(async {
                tokio::select! {
                    result = entered => result.expect("checkpoint sender dropped without signaling"),
                    () = wake.notified() => panic!(
                        "worker finished before checkpoint {gate_id} for scope {}: {:?}",
                        req.params["scope"], (pending.poll)(&ctx),
                    ),
                }
            });
            assert!((pending.poll)(&ctx).is_none());
            *clock.lock().unwrap() = start + Duration::from_millis(250);
            let response = (pending.poll)(&ctx).expect("reply cutoff must return a payload");
            assert!(response.success, "{response:?}");
            assert!((pending.poll)(&ctx).is_none(), "only one terminal reply");
            assert!(pending
                .cancellation
                .as_ref()
                .unwrap()
                .cancel_requested_before_commit());
            drop(release);
            runtime.block_on(wake.notified());
            response.data
        }

        fn assert_timeout(data: &Value, uncovered: &[&str]) {
            let text = data["text"].as_str().unwrap();
            let header = text.lines().next().unwrap();
            assert_eq!(data["inspect_terminal"], "partial", "{data:#}");
            assert_eq!(data["complete"], false, "{data:#}");
            assert!(
                header.starts_with("PARTIAL: ") && text.contains("didn't finish this time. Retry."),
                "{header}"
            );
            assert!(!text.contains("scope_walk_truncated"), "{text}");
            let gaps = data["summary"]["diagnostics"]["gaps"].as_array().unwrap();
            let paths = gaps
                .iter()
                .filter(|gap| gap["kind"] == "uncovered_file")
                .map(|gap| gap["file"].as_str().unwrap())
                .collect::<Vec<_>>();
            let details = &data["details"];
            let expected = &uncovered[..uncovered.len().min(2)];
            assert_eq!(paths, expected, "{data:#}");
            assert_eq!(
                details["diagnostics_uncovered_files"],
                serde_json::json!(expected)
            );
            assert_eq!(
                details["diagnostics_uncovered_files_list_envelope"]["total"]["value"],
                uncovered.len(),
                "{data:#}"
            );
        }

        #[test]
        fn outside_rust_checkout_at_cutoff_does_not_suggest_retry() {
            let (_root, ctx, mut req) = fixture(true);
            let (_checkout, _file) = outside_rust_checkout(&mut req);
            for after_inventory in [false, true] {
                let data = cutoff(Arc::clone(&ctx), &req, after_inventory);
                assert_eq!(data["inspect_terminal"], "partial", "{data:#}");
                let text = data["text"].as_str().unwrap();
                assert_eq!(
                    text.lines().next(),
                    Some("PARTIAL: Rust wasn't checked for errors (outside this session's project folder; AFT runs the Rust checker only inside it)."),
                    "{data:#}"
                );
                assert!(
                    text.lines().any(|line| line
                        == "- Rust errors: 1 file; outside this session's project folder."),
                    "{data:#}"
                );
                assert!(!text.contains("Retry"), "{text}");
                let reason = data["partial_reason"].as_str().unwrap();
                assert!(
                    reason.contains("outside this session's project folder"),
                    "{reason}"
                );
                assert!(!reason.contains("retry"), "{reason}");
            }
        }

        #[test]
        fn cutoff_only_suppresses_diagnostics_timeout_for_a_complete_outside_inventory() {
            let (_root, ctx, mut req) = fixture(true);
            let (_checkout, file) = outside_rust_checkout(&mut req);
            let has_timeout_gap = |data: &Value| {
                data["summary"]["diagnostics"]["gaps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|gap| gap["kind"] == "analysis_incomplete")
            };
            let outside = cutoff(Arc::clone(&ctx), &req, true);
            assert!(!has_timeout_gap(&outside), "{outside:#}");

            req.params["scope"] = serde_json::json!(["document", file]);
            req.params["topK"] = 20.into();
            for after_inventory in [false, true] {
                let mixed = cutoff(Arc::clone(&ctx), &req, after_inventory);
                assert!(has_timeout_gap(&mixed), "{mixed:#}");
                let text = mixed["text"].as_str().unwrap();
                assert!(text.contains("didn't finish this time. Retry."), "{text}");
                assert!(
                    text.contains("outside this session's project folder."),
                    "{text}"
                );
                if after_inventory {
                    assert!(
                        text.contains("couldn't confirm the files are current. Retry."),
                        "{text}"
                    );
                }
            }
        }

        #[test]
        fn external_typescript_keeps_timeout_and_retry_at_cutoff() {
            let (_root, ctx, mut req) = fixture(true);
            let (checkout, rust) = outside_rust_checkout(&mut req);
            let typescript = checkout.path().join("src/side.ts");
            std::fs::write(&typescript, "export const side = 1;\n").unwrap();
            std::fs::write(checkout.path().join("tsconfig.json"), "{}").unwrap();
            req.params["scope"] = serde_json::json!(typescript);
            for after_inventory in [false, true] {
                let data = cutoff(Arc::clone(&ctx), &req, after_inventory);
                let text = data["text"].as_str().unwrap();
                assert!(!text.contains("outside this session"), "{text}");
                assert!(text.contains("didn't finish this time. Retry."), "{text}");
                assert!(data["partial_reason"]
                    .as_str()
                    .unwrap()
                    .contains("retry aft_inspect"));
            }

            req.params["scope"] = serde_json::json!([rust, typescript]);
            req.params["topK"] = 20.into();
            let data = cutoff(ctx, &req, true);
            let text = data["text"].as_str().unwrap();
            assert!(
                text.contains("- Rust errors: 1 file; outside this session's project folder."),
                "{text}"
            );
            assert!(text.contains("didn't finish this time. Retry."), "{text}");
        }

        #[test]
        fn external_python_is_not_retryable_at_cutoff() {
            let (_root, ctx, mut req) = fixture(true);
            let (checkout, _) = outside_rust_checkout(&mut req);
            let python = checkout.path().join("src/side.py");
            std::fs::write(&python, "side = 1\n").unwrap();
            std::fs::write(
                checkout.path().join("pyproject.toml"),
                "[project]\nname = \"side\"\n",
            )
            .unwrap();
            req.params["scope"] = serde_json::json!(python);
            for after_inventory in [false, true] {
                let data = cutoff(Arc::clone(&ctx), &req, after_inventory);
                let text = data["text"].as_str().unwrap();
                assert_eq!(text.lines().next(), Some("PARTIAL: Python wasn't checked for errors (outside this session's project folder; AFT runs the Python checker only inside it)."), "{text}");
                assert!(
                    text.contains(
                        "- Python errors: 1 file; outside this session's project folder."
                    ),
                    "{text}"
                );
                assert!(!text.contains("Retry"), "{text}");
                assert!(
                    !data["partial_reason"].as_str().unwrap().contains("retry"),
                    "{data:#}"
                );
            }
        }

        #[test]
        fn outside_rust_checkout_at_cutoff_prints_absolute_affected_file_path() {
            let (_root, ctx, mut req) = fixture(true);
            let (_checkout, file) = outside_rust_checkout(&mut req);
            let data = cutoff(ctx, &req, true);
            let gap = data["summary"]["diagnostics"]["gaps"]
                .as_array()
                .unwrap()
                .iter()
                .find(|gap| gap["kind"] == "uncovered_file")
                .unwrap();
            let expected = file.to_string_lossy().replace('\\', "/");
            assert_eq!(gap["file"], expected);
            assert_eq!(data["scope_roots"], serde_json::json!([expected]));
            assert_eq!(
                data["details"]["diagnostics_uncovered_files"],
                serde_json::json!([expected])
            );
            let text = crate::subc_format::format_inspect_for_test(&Response {
                id: req.id,
                success: true,
                data,
                notices: Default::default(),
            });
            assert!(
                text.contains(&format!("Affected files:\n  {expected}")),
                "{text}"
            );
        }

        #[test]
        fn cutoff_before_walk_reports_directory_count_pending() {
            for diagnostics in [true, false] {
                let (_root, ctx, req) = fixture(diagnostics);
                let data = cutoff(ctx, &req, false);
                if diagnostics {
                    assert_timeout(&data, &["reader/tests.rs"]);
                }
                assert_eq!(data["scope_files"], 1, "{data:#}");
                assert_eq!(data["scope_files_complete"], false, "{data:#}");
                assert!(
                    data["gaps"].as_array().unwrap().iter().any(|gap| {
                        gap["kind"] == "scope_inventory_pending"
                            && gap["reason"] == "directory files not yet counted"
                    }),
                    "{data:#}"
                );
                let text = data["text"].as_str().unwrap();
                assert!(text.starts_with("PARTIAL: "), "{text}");
                assert!(text.contains("didn't finish this time. Retry."), "{text}");
                assert!(
                    text.contains("- Scope: not all files were counted. Retry."),
                    "{text}"
                );
                assert!(!text.contains("(file walk incomplete)"), "{text}");
            }
        }

        #[test]
        fn cutoff_after_walk_reports_inventory_and_pages_named_diagnostics_gaps() {
            let (_root, ctx, req) = fixture(true);
            let data = cutoff(ctx, &req, true);
            assert_eq!(data["scope_files"], 3, "{data:#}");
            assert_timeout(&data, &FILES);
            assert!(data["text"]
                .as_str()
                .unwrap()
                .contains("shown 2 of 3 items (cap)"));
            assert_ne!(data["scope_files_complete"], false, "{data:#}");
            assert!(
                !data["gaps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|gap| { gap["kind"] == "scope_inventory_pending" }),
                "{data:#}"
            );
        }

        #[test]
        fn walk_with_expired_phase_deadline_reports_real_truncation() {
            let (_root, ctx, req) = fixture(true);
            let response = handle_inspect_payload(
                &req,
                &ctx,
                None,
                false,
                false,
                &[],
                &[],
                &[],
                &[],
                false,
                None,
                Some(InspectRequestDeadline::new(Duration::ZERO, Duration::ZERO)),
                None,
                None,
                Vec::new(),
                None,
            );
            assert!(response.success, "{response:?}");
            let data = response.data;
            assert_eq!(data["scope_files_complete"], false, "{data:#}");
            let text = data["text"].as_str().unwrap();
            assert!(
                text.contains("- Scope: not all files were counted. Retry."),
                "{text}"
            );
            assert!(
                data["summary"]["diagnostics"]["gaps"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|gap| { gap["producer"] == "scoped file walk" }),
                "{data:#}"
            );
        }
    }

    mod inspect_request_deadline_tests {
        use super::*;

        fn fixture() -> (tempfile::TempDir, Arc<AppContext>, RawRequest) {
            let root = tempfile::tempdir().unwrap();
            for name in ["one.rs", "two.rs"] {
                std::fs::write(root.path().join(name), "fn main() {}\n").unwrap();
            }
            let ctx = deferred_test_context(root.path());
            let mut request = inspect_request("inspect-request-deadline");
            request.session_id = Some("alfonso:bg_inspect-request-deadline".into());
            request.params = serde_json::json!({"scope": ["one.rs", "two.rs"]});
            (root, ctx, request)
        }

        fn assert_capped(ctx: Arc<AppContext>, request: &RawRequest) -> Response {
            let start = Instant::now();
            let clock = Arc::new(Mutex::new(start));
            let now = clock.clone();
            let wake = crate::response_finalize::DeferredResponseWake::default();
            let _wake = wake.install();
            let DispatchOutcome::Deferred(mut pending) = handle_inspect_deferred_with_clock(
                request,
                ctx.clone(),
                false,
                None,
                None,
                move || *now.lock().unwrap(),
            ) else {
                panic!("inspect must be deferred")
            };
            // The transport can poll on a thread without the request's scope.
            let _poll_names = aft_base::host_tool_names::ReplyToolNames::Plugin.enter();
            let cancellation = pending.cancellation.clone().unwrap();
            assert_eq!(pending.poll_interval(), Some(Duration::from_millis(50)));
            assert!((pending.poll)(&ctx).is_none());
            *clock.lock().unwrap() = start + Duration::from_secs(15);
            let response = (pending.poll)(&ctx)
                .expect("inspect must answer while the producer is still held, before the 25s client deadline");
            assert!(response.success, "{}", response.data);
            assert_eq!(response.data["inspect_terminal"], "partial");
            assert_eq!(response.data["complete"], false);
            assert!(response.data["text"]
                .as_str()
                .unwrap()
                .starts_with("PARTIAL: "));
            assert!(cancellation.cancel_requested_before_commit());
            assert!((pending.poll)(&ctx).is_none(), "only one terminal reply");
            response
        }

        #[test]
        fn reply_catalog_inspect_deadline_poll_keeps_its_callers_names() {
            let (_root, ctx, mut request) = fixture();
            request.params["sections"] = serde_json::json!("diagnostics");
            let _held = ctx.lsp();
            aft_base::host_tool_names::for_each_reply_catalog(|catalog, bare| {
                let inspect = if bare { "inspect" } else { "aft_inspect" };
                let response = assert_capped(ctx.clone(), &request);
                let reason = response.data["partial_reason"].as_str().unwrap();
                assert!(
                    reason.ends_with(&format!("; retry {inspect}.")),
                    "{catalog}: {reason}"
                );
            });
        }

        #[test]
        fn inspect_request_deadline_caps_scoped_and_unscoped_below_client() {
            let (_root, ctx, mut request) = fixture();
            for params in [serde_json::json!({}), request.params.clone()] {
                request.params = params;
                let deadline = InspectRequestDeadline::for_request(&request, &ctx.config());
                assert!(deadline.budget <= Duration::from_secs(20));
                assert_eq!(
                    deadline.terminal_at - deadline.work_at,
                    Duration::from_secs(5)
                );
            }
        }

        #[test]
        fn inspect_request_deadline_recognizes_completed_worker_timeout() {
            let deadline =
                InspectRequestDeadline::new(Duration::from_secs(10), INSPECT_TERMINAL_MARGIN);
            let response = build_inspect_terminal(
                "inspect-completed-timeout",
                &InspectPhaseLog::for_request("inspect-completed-timeout"),
                request_deadline_terminal(None, deadline),
            );
            assert_eq!(response.data["failure_reason"], "inspect_request_timeout");
            // A completed worker's typed terminal must take the same PARTIAL
            // fallback as an unfinished worker at the pending-response cutoff.
            assert_eq!(inspect_failure_reason(&response), "inspect_request_timeout");
        }

        #[test]
        fn inspect_request_deadline_reserves_final_stat_verification() {
            let (_root, ctx, request) = fixture();
            let start = Instant::now();
            let deadline = InspectRequestDeadline::for_request_at(&request, &ctx.config(), start);
            assert_eq!(deadline.work_at(), start + Duration::from_secs(15));
            assert_eq!(
                deadline.diagnostics_deadline_at(start),
                start + Duration::from_secs(14)
            );
            let nearly_done = start + Duration::from_millis(14_500);
            assert_eq!(deadline.diagnostics_deadline_at(nearly_done), nearly_done);
            assert!(
                deadline.diagnostics_deadline_at(start + Duration::from_secs(20))
                    <= deadline.work_at()
            );
        }

        #[test]
        fn inspect_request_deadline_held_language_server_names_both_files() {
            let (_root, ctx, mut request) = fixture();
            let held = ctx.lsp();
            for sections in [None, Some("diagnostics")] {
                if let Some(sections) = sections {
                    request.params["sections"] = serde_json::json!(sections);
                }
                let response = assert_capped(ctx.clone(), &request);
                let gaps = response.data["summary"]["diagnostics"]["gaps"]
                    .as_array()
                    .unwrap();
                for file in ["one.rs", "two.rs"] {
                    assert!(gaps.iter().any(|gap| {
                        gap["file"] == file && gap["reason"] ==
                         crate::inspect::diagnostics_category::current_content_unverified_reason()
                    }));
                }
            }
            drop(held);
        }

        #[test]
        fn inspect_request_deadline_held_tier2_current_analysis_is_partial() {
            let (_root, ctx, mut request) = fixture();
            request.params["sections"] = serde_json::json!("dead_code");
            let manager = ctx.inspect_manager();
            manager.set_tier2_in_flight_for_test(InspectCategory::DeadCode, true);
            manager.hold_in_flight_lock_for_test(|| {
                let response = assert_capped(ctx.clone(), &request);
                assert_eq!(response.data["summary"]["dead_code"]["complete"], false);
                assert!(response.data["summary"]["dead_code"].get("count").is_none());
                assert!(response.data["summary"].get("duplicates").is_none());
                assert_eq!(
                    response.data["summary"]["diagnostics"]["status"],
                    "not_requested"
                );
            });
            manager.set_tier2_in_flight_for_test(InspectCategory::DeadCode, false);
        }

        #[test]
        fn inspect_request_deadline_worker_policy_does_not_hold_setup() {
            let (_root, ctx, mut request) = fixture();
            request.params["worker_session"] = serde_json::json!(true);
            let held = ctx.lsp();
            let worker_ctx = ctx.clone();
            let (sender, receiver) = mpsc::channel();
            let worker = std::thread::spawn(move || {
                sender.send(assert_capped(worker_ctx, &request)).unwrap();
            });
            // The timeout only guards against a broken test setup. The worker
            // advances the injected request clock without waiting for wall time.
            let response = receiver.recv_timeout(Duration::from_secs(10)).expect(
                "worker policy must not block setup behind the held language-server manager",
            );
            assert_eq!(response.data["inspect_terminal"], "partial");
            drop(held);
            worker.join().unwrap();
        }

        #[test]
        fn inspect_request_deadline_unscoped_callgraph_stays_building() {
            let (_root, ctx, mut request) = fixture();
            request.params = serde_json::json!({});
            let manager = ctx.inspect_manager();
            manager.set_tier2_in_flight_for_test(InspectCategory::DeadCode, true);
            manager.hold_in_flight_lock_for_test(|| {
                let response = assert_capped(ctx.clone(), &request);
                for category in ["dead_code", "unused_exports", "duplicates", "cycles"] {
                    assert_eq!(response.data["summary"][category]["complete"], false);
                    assert!(response.data["summary"][category].get("count").is_none());
                }
            });
            manager.set_tier2_in_flight_for_test(InspectCategory::DeadCode, false);
        }
    }

    #[test]
    #[ignore = "cold linked-worktree profile; requires AFT_INSPECT_COLD_PROFILE_OUTPUT"]
    fn inspect_cold_workspace_profile() {
        let source = Path::new(crate::test_support::manifest_dir()).join("../..");
        let scratch = source.join("target/scratch/inspect-cold-profile");
        std::fs::create_dir_all(&scratch).unwrap();
        // Build-server snapshots expose a read-only .git. Give linked worktrees
        // their own writable repository rather than registering them there.
        let repository_dir = tempfile::tempdir_in(&scratch).unwrap();
        let repository = repository_dir.path().join("repository");
        assert!(std::process::Command::new("git")
            .args([
                "-c",
                "safe.directory=*",
                "clone",
                "--no-hardlinks",
                "--no-checkout"
            ])
            .arg(&source)
            .arg(&repository)
            .status()
            .unwrap()
            .success());
        let mut measurements = Vec::new();
        for (name, params) in [
            ("scoped-default", serde_json::json!({})),
            (
                "scoped-diagnostics",
                serde_json::json!({"sections": "diagnostics"}),
            ),
            (
                "scoped-dead-code",
                serde_json::json!({"sections": "dead_code"}),
            ),
            ("unscoped", serde_json::json!({})),
        ] {
            let dir = tempfile::Builder::new()
                .prefix(name)
                .tempdir_in(&scratch)
                .unwrap();
            let root = dir.path().join("checkout");
            let status = std::process::Command::new("git")
                .args(["worktree", "add", "--detach"])
                .arg(&root)
                .arg("HEAD")
                .current_dir(&repository)
                .status()
                .unwrap();
            assert!(status.success());
            let storage = dir.path().join("storage");
            let mut config = Config::default();
            config.project_root = Some(root.clone());
            config.storage_dir = Some(storage.clone());
            config.indexes.trigram = false;
            config.indexes.semantic = false;
            let ctx = Arc::new(crate::test_context(
                Box::new(crate::parser::TreeSitterProvider::new()),
                config,
            ));
            ctx.set_harness(crate::harness::Harness::Opencode);
            let configure: RawRequest = serde_json::from_value(serde_json::json!({
                "id": format!("{name}-configure"), "command": "configure",
                "params": {"project_root": root, "storage_dir": storage, "harness": "opencode",
                    "config": {"indexes": {"trigram": false, "semantic": false}}}
            }))
            .unwrap();
            let start = Instant::now();
            let response = crate::commands::configure::handle_configure(&configure, &ctx);
            assert!(response.success, "{}", response.data);
            let configure_ms = start.elapsed().as_millis();
            let mut request = inspect_request(name);
            request.session_id = Some("alfonso:bg_inspect-cold-profile".into());
            request.params = params;
            request.params["worker_session"] = serde_json::json!(true);
            if name != "unscoped" {
                request.params["scope"] = serde_json::json!([
                    "crates/aft/src/commands/inspect.rs",
                    "crates/aft/src/inspect/manager.rs"
                ]);
            }
            let start = Instant::now();
            let DispatchOutcome::Deferred(mut pending) =
                handle_inspect_deferred(&request, ctx.clone())
            else {
                panic!("inspect must be deferred");
            };
            let response = loop {
                if let Some(response) = (pending.poll)(&ctx) {
                    break response;
                }
                assert!(
                    start.elapsed() < Duration::from_secs(240),
                    "profile exceeded 240s"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            let elapsed_ms = start.elapsed().as_millis();
            let phases = crate::inspect::inspect_phase_log_for_request(name).unwrap();
            let phases = phases.records.iter().map(|phase| serde_json::json!({
                "phase": phase.entry, "start_ms": phase.started.saturating_duration_since(start).as_millis(),
                "duration_ms": phase.duration_ms(), "error": phase.terminal_error(),
            })).collect::<Vec<_>>();
            let measurement = serde_json::json!({
                "case": name, "configure_ms": configure_ms, "elapsed_ms": elapsed_ms,
                "phases": phases, "response": response,
            });
            eprintln!("cold inspect {name}: configure={configure_ms}ms inspect={elapsed_ms}ms phases={phases:?}");
            measurements.push(measurement);
            std::fs::write(
                std::env::var_os("AFT_INSPECT_COLD_PROFILE_OUTPUT").unwrap(),
                serde_json::to_vec_pretty(&measurements).unwrap(),
            )
            .unwrap();
            drop(ctx);
        }
    }

    #[test]
    fn scoped_inspect_observes_resolver_configs_once_per_request() {
        use crate::inspect::cache::resolver_config_walk_count_for_test;

        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::write(root.join("index.ts"), "export const value = 1;\n").unwrap();
        std::fs::write(root.join("tsconfig.json"), r#"{"extends":"./settings"}"#).unwrap();
        // An extensionless config is not an inspect source. Editing it must
        // invalidate the resolver fingerprint rather than source freshness.
        let dependency = root.join("settings");
        std::fs::write(&dependency, "{}").unwrap();
        let ctx = deferred_test_context(root);
        ctx.update_config(|config| config.indexes.callgraph = false);
        let manager = ctx.inspect_manager();
        manager.set_automatic_tier2_refresh_allowed(false);
        let snapshot = build_snapshot(&ctx).unwrap();
        let seeded = [InspectCategory::UnusedExports, InspectCategory::Cycles];
        for category in seeded {
            let outcome = manager.tier2_run_with_reuse_blocking_fresh(
                snapshot.clone(),
                category,
                JobScope::for_project(snapshot.project_root.clone()),
            );
            assert!(matches!(outcome, JobOutcome::Fresh { .. }), "{outcome:?}");
        }

        let run = |id: &str| {
            let mut req = inspect_request(id);
            req.params =
                serde_json::json!({"scope": "index.ts", "sections": ["unused_exports", "cycles"]});
            let scope = parse_scope(&req, &ctx, &snapshot.project_root).unwrap();
            let before = resolver_config_walk_count_for_test();
            let response = run_blocking_inspect_body(
                &req,
                &ctx,
                &snapshot,
                &scope,
                ApplicableServerSnapshot::default(),
                false,
                false,
                InspectPhaseLog::for_request(id.to_owned()),
                InspectRequestDeadline::new(Duration::from_secs(60), Duration::from_secs(1)),
                None,
            );
            assert!(response.success, "{response:?}");
            assert_eq!(resolver_config_walk_count_for_test() - before, 1, "{id}");
            response.data
        };

        let first = run("inspect-before-resolver-edit");
        for category in seeded {
            assert!(
                first["summary"][category.as_str()]["count"].is_u64(),
                "{first:#}"
            );
        }
        std::fs::write(&dependency, r#"{"compilerOptions":{"target":"ES2022"}}"#).unwrap();
        let second = run("inspect-after-resolver-edit");
        for category in seeded {
            assert_eq!(
                second["summary"][category.as_str()]["not_computed"],
                true,
                "{second:#}"
            );
        }
    }

    #[test]
    fn scoped_named_inspect_sections_only_read_requested_tier2_categories() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        std::fs::write(root.join("index.ts"), "export const value = 1;\n").unwrap();
        let ctx = deferred_test_context(root);
        ctx.update_config(|config| config.indexes.callgraph = false);
        let manager = ctx.inspect_manager();
        manager.set_automatic_tier2_refresh_allowed(false);
        let snapshot = build_snapshot(&ctx).unwrap();
        for category in [
            InspectCategory::UnusedExports,
            InspectCategory::Duplicates,
            InspectCategory::Cycles,
            InspectCategory::Complexity,
        ] {
            let outcome = manager.tier2_run_with_reuse_blocking_fresh(
                snapshot.clone(),
                category,
                JobScope::for_project(snapshot.project_root.clone()),
            );
            assert!(matches!(outcome, JobOutcome::Fresh { .. }), "{outcome:?}");
        }

        let mut req = inspect_request("scoped-named-tier2");
        req.params =
            serde_json::json!({"scope": "index.ts", "sections": ["unused_exports", "cycles"]});
        let scope = parse_scope(&req, &ctx, &snapshot.project_root).unwrap();
        test_counters::TIER2_CACHE_READS.with_borrow_mut(Vec::clear);
        let response = run_blocking_inspect_body(
            &req,
            &ctx,
            &snapshot,
            &scope,
            ApplicableServerSnapshot::default(),
            false,
            false,
            InspectPhaseLog::for_request(req.id.clone()),
            InspectRequestDeadline::new(Duration::from_secs(60), Duration::from_secs(1)),
            None,
        );
        assert!(response.success, "{response:?}");
        assert_eq!(
            test_counters::TIER2_CACHE_READS.with_borrow_mut(std::mem::take),
            [InspectCategory::UnusedExports, InspectCategory::Cycles],
        );
        let payload = response.data;
        for section in ["unused_exports", "cycles"] {
            assert!(payload["summary"][section]["count"].is_u64(), "{payload:#}");
        }
        for section in ["dead_code", "duplicates", "complexity"] {
            for shape in ["summary", "details"] {
                assert!(payload[shape].get(section).is_none(), "{payload:#}");
            }
        }
        let text = payload["text"].as_str().unwrap();
        for label in ["Dead code", "Duplicates", "Complexity"] {
            assert!(!text.contains(label), "{text}");
        }
        assert_eq!(payload["summary"]["metrics"]["status"], "not_requested");
        let stat_phase = payload["wait_stamp"]["phases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|phase| phase["id"] == "stat_verification")
            .unwrap();
        assert_eq!(stat_phase["category"], "metrics");
        assert_eq!(
            stat_phase["also_satisfied"],
            serde_json::json!([
                "diagnostics",
                "metrics",
                "todos",
                "unused_exports",
                "cycles"
            ]),
        );
    }

    #[test]
    #[ignore = "real-checkout inspect walk and output measurement; requires AFT_INSPECT_WALK_PROFILE_ROOT"]
    fn inspect_checkout_walk_profile() {
        use crate::walk_profile;
        let root =
            std::fs::canonicalize(std::env::var_os("AFT_INSPECT_WALK_PROFILE_ROOT").unwrap())
                .unwrap();
        let output =
            std::path::PathBuf::from(std::env::var_os("AFT_INSPECT_WALK_PROFILE_OUTPUT").unwrap());
        let requested_scope = std::env::var("AFT_INSPECT_WALK_PROFILE_SCOPE")
            .unwrap_or_else(|_| "crates/aft-engine/src/inspect".to_string());
        let requested_sections: Value = std::env::var("AFT_INSPECT_WALK_PROFILE_SECTIONS")
            .map(|sections| serde_json::from_str(&sections).unwrap())
            .unwrap_or_else(|_| {
                serde_json::json!(["dead_code", "unused_exports", "duplicates", "cycles"])
            });
        let storage = tempfile::tempdir().unwrap();
        let mut config = crate::config::Config::default();
        config.project_root = Some(root.clone());
        config.storage_dir = Some(storage.path().to_path_buf());
        config.indexes.trigram = false;
        config.indexes.semantic = false;
        config.inspect.tier2_pass_timeout_ms = 600_000;
        let ctx = crate::test_context(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_harness(crate::harness::Harness::Opencode);
        ctx.isolate_cold_build_limiter_for_test(2);
        let configure = RawRequest {
            id: "inspect-profile-configure".to_string(),
            command: "configure".to_string(),
            lsp_hints: None,
            session_id: None,
            params: serde_json::json!({
                "project_root": root, "storage_dir": storage.path(), "harness": "opencode",
                "config": {
                    "indexes": {"trigram": false, "semantic": false, "callgraph": true},
                },
            }),
        };
        let configured = crate::commands::configure::handle_configure(&configure, &ctx);
        assert!(configured.success, "{}", configured.data);
        let repeat_scoped = std::env::var_os("AFT_INSPECT_WALK_PROFILE_REPEAT_SCOPED").is_some();
        if repeat_scoped {
            crate::commands::configure::drain_deferred_configure_maintenance(&ctx);
            crate::commands::configure::ensure_project_watcher(&ctx);
            assert!(
                ctx.watcher_runtime_active(),
                "profile requires a live watcher"
            );
        }
        ctx.inspect_manager()
            .set_automatic_tier2_refresh_allowed(false);
        // Seed heavy analyzers outside the command's per-phase deadline, so a
        // large checkout measures cache reuse rather than timeout handling.
        let snapshot = build_snapshot(&ctx).unwrap();
        assert_eq!(
            snapshot.project_root,
            crate::path_identity::canonicalize_normalized(&root)
        );
        assert!(snapshot.inspect_writer && snapshot.callgraph_writer);
        let scope = JobScope::for_project(root.clone());
        for category in InspectCategory::active().iter().copied() {
            eprintln!("inspect profile seed starting: {category}");
            let outcome = if category.is_tier2() {
                ctx.inspect_manager().tier2_run_with_reuse_blocking_fresh(
                    snapshot.clone(),
                    category,
                    scope.clone(),
                )
            } else if matches!(category, InspectCategory::Metrics | InspectCategory::Todos) {
                ctx.inspect_manager().submit_category_until(
                    snapshot.clone(),
                    category,
                    scope.clone(),
                    Instant::now() + Duration::from_secs(900),
                )
            } else {
                continue;
            };
            assert!(
                matches!(outcome, JobOutcome::Fresh { .. }),
                "{category}: {outcome:?}"
            );
            eprintln!("inspect profile seed completed: {category}");
        }
        let mut measurements = Vec::new();
        let cases = if repeat_scoped {
            [
                "scoped-first",
                "scoped-repeat-1",
                "scoped-repeat-2",
                "scoped-repeat-3",
            ]
            .into_iter()
            .map(|name| {
                (
                    name,
                    (!requested_scope.is_empty()).then_some(requested_scope.as_str()),
                )
            })
            .collect::<Vec<_>>()
        } else {
            vec![
                ("unscoped", None),
                ("scoped", Some(requested_scope.as_str())),
            ]
        };
        let unix_micros = || {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_micros() as u64
        };
        for (name, scope) in cases {
            walk_profile::take();
            let mut params = serde_json::json!({"scope": scope, "top_k": 100});
            if !requested_sections.is_null() {
                params["sections"] = requested_sections.clone();
            }
            let req = RawRequest {
                id: name.to_string(),
                command: "inspect".to_string(),
                lsp_hints: None,
                session_id: None,
                params,
            };
            let started_unix_us = unix_micros();
            let started = Instant::now();
            let cpu = walk_profile::cpu_ms();
            let snapshot = build_snapshot(&ctx).unwrap();
            let parsed_scope = parse_scope(&req, &ctx, &snapshot.project_root).unwrap();
            let response = run_blocking_inspect_body(
                &req,
                &ctx,
                &snapshot,
                &parsed_scope,
                ApplicableServerSnapshot::default(),
                false,
                false,
                InspectPhaseLog::for_request(name.to_string()),
                InspectRequestDeadline::new(Duration::from_secs(900), Duration::from_secs(1)),
                None,
            );
            let finished_unix_us = unix_micros();
            let measurement = serde_json::json!({
                "case": name, "ms": started.elapsed().as_secs_f64() * 1000.0,
                "cpu_ms": walk_profile::cpu_ms() - cpu, "walks": walk_profile::take(),
                "started_unix_us": started_unix_us, "finished_unix_us": finished_unix_us,
                "response": response.data,
            });
            eprintln!("inspect checkout profile {}", serde_json::to_string(&serde_json::json!({
                "case": name, "ms": measurement["ms"], "cpu_ms": measurement["cpu_ms"], "walks": measurement["walks"],
            })).unwrap());
            assert!(response.success, "{measurement:#}");
            if repeat_scoped {
                measurements.push(measurement);
                continue;
            }
            let snapshot = build_snapshot(&ctx).unwrap();
            let cache = ctx.inspect_manager().cache_for_snapshot(&snapshot).unwrap();
            let mut measurement = measurement;
            let caller_scope = scope.map_or_else(
                || JobScope::for_project(root.clone()),
                |relative| JobScope::from_roots(root.clone(), vec![root.join(relative)]),
            );
            for category in [
                InspectCategory::DeadCode,
                InspectCategory::UnusedExports,
                InspectCategory::Duplicates,
                InspectCategory::Cycles,
            ] {
                let aggregate = cache
                    .latest_aggregate_any_hash(category)
                    .unwrap()
                    .expect("persisted category aggregate");
                if category == InspectCategory::DeadCode {
                    assert_eq!(
                        aggregate["callgraph_available"], true,
                        "dead-code comparison requires a real call graph"
                    );
                }
                measurement["full_aggregates"][category.as_str()] = aggregate;
                let outcome = ctx.inspect_manager().tier2_run_with_reuse_blocking_fresh(
                    snapshot.clone(),
                    category,
                    caller_scope.clone(),
                );
                let JobOutcome::Fresh { payload } = outcome else {
                    panic!("{category}: {outcome:?}");
                };
                measurement["job_aggregates"][category.as_str()] = payload;
                assert!(
                    measurement["response"]["summary"]
                        .get(category.as_str())
                        .is_some(),
                    "{measurement:#}"
                );
            }
            measurements.push(measurement);
        }
        std::fs::create_dir_all(output.parent().unwrap()).unwrap();
        std::fs::write(output, serde_json::to_vec_pretty(&measurements).unwrap()).unwrap();
    }
    #[test]
    fn root_too_broad_inspect_refuses_snapshot() {
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        ctx.set_degraded_reasons(vec!["root_too_broad".into()]);
        let response = super::build_snapshot(&ctx)
            .err()
            .expect("broad root must not create a snapshot");
        assert_eq!(response.data["code"], "root_too_broad");
    }

    use super::*;

    #[test]
    fn inspect_stats_deadline_bounds_unsupported_walk() {
        let root = tempfile::tempdir().unwrap();
        for i in 0..32 {
            let dir = root.path().join(format!("dir{i}"));
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("unsupported.xyz"), "not source").unwrap();
        }
        crate::callgraph::PROJECT_WALK_ENTRIES.with(|count| count.set(0));
        INSPECT_STAT_CALLS.with(|count| count.set(0));
        let result = capture_inspect_root_stats_while(
            root.path(),
            None,
            || crate::callgraph::PROJECT_WALK_ENTRIES.with(|count| count.get() < 8),
            || "inspect_request_timeout".to_string(),
        );
        let visited = crate::callgraph::PROJECT_WALK_ENTRIES.with(std::cell::Cell::get);
        assert!(
            visited <= 8,
            "walk visited {visited} entries after its budget"
        );
        assert_eq!(result.unwrap_err(), "inspect_request_timeout");
        assert_eq!(INSPECT_STAT_CALLS.with(std::cell::Cell::get), 0);
    }

    #[test]
    fn inspect_stats_deadline_checks_after_hidden_and_gitignored_siblings() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "0-ignored*\n").unwrap();
        let source_dir = root.path().join("src");
        let nested_dir = source_dir.join("a-nested");
        std::fs::create_dir(&source_dir).unwrap();
        std::fs::create_dir(&nested_dir).unwrap();
        for (dir, names) in [
            (
                source_dir.as_path(),
                [
                    ".hidden-before.rs",
                    "0-ignored-before.rs",
                    "0-ignored-extra.rs",
                    "z-later.rs",
                ],
            ),
            (
                nested_dir.as_path(),
                [
                    ".hidden-child.rs",
                    "0-ignored-child.rs",
                    "a-first.rs",
                    "z-nested.rs",
                ],
            ),
        ] {
            for name in names {
                std::fs::write(dir.join(name), "pub fn fixture() {}\n").unwrap();
            }
        }

        crate::callgraph::PROJECT_WALK_FILTER_ENTRIES.with(|entries| entries.borrow_mut().clear());
        crate::callgraph::PROJECT_WALK_ACCEPTED_FILTER_ENTRIES
            .with(|entries| entries.borrow_mut().clear());
        let expired_at_nested_entry = Arc::new(AtomicBool::new(false));
        let budget_expired = Arc::clone(&expired_at_nested_entry);
        let nested_for_budget = nested_dir.clone();
        // Sorting makes a-nested the first visible entry after src's hidden and ignored siblings.
        let files = crate::callgraph::walk_project_files_while_sorted_for_test(
            root.path(),
            if crate::data_layer::read_fence::active() {
                crate::project_walk::IgnoreFileAccess::Fenced
            } else {
                crate::project_walk::IgnoreFileAccess::Allowed
            },
            move || {
                if budget_expired.load(Ordering::Relaxed) {
                    return false;
                }
                let current_path = crate::callgraph::PROJECT_WALK_FILTER_ENTRIES
                    .with(|entries| entries.borrow().last().cloned());
                if let Some(current_path) = current_path {
                    if current_path == nested_for_budget {
                        let nested_was_accepted =
                            crate::callgraph::PROJECT_WALK_ACCEPTED_FILTER_ENTRIES
                                .with(|entries| entries.borrow().contains(&nested_for_budget));
                        if !nested_was_accepted {
                            budget_expired.store(true, Ordering::Relaxed);
                            return false;
                        }
                    } else if current_path.starts_with(&nested_for_budget) {
                        budget_expired.store(true, Ordering::Relaxed);
                        return false;
                    }
                }
                true
            },
        )
        .collect::<Vec<_>>();
        let filtered_paths =
            crate::callgraph::PROJECT_WALK_FILTER_ENTRIES.with(|entries| entries.borrow().clone());
        let accepted_paths = crate::callgraph::PROJECT_WALK_ACCEPTED_FILTER_ENTRIES
            .with(|entries| entries.borrow().clone());

        assert!(
            expired_at_nested_entry.load(Ordering::Relaxed),
            "budget did not expire at the nested directory entry"
        );
        assert!(files.is_empty(), "expired walk returned {files:?}");
        assert!(
            filtered_paths.contains(&source_dir),
            "walk did not enter src: {filtered_paths:?}"
        );
        assert!(
            filtered_paths.contains(&nested_dir),
            "walk did not reach the subdirectory after hidden and ignored siblings: {filtered_paths:?}"
        );
        assert!(
            accepted_paths
                .iter()
                .all(|path| !path.starts_with(&nested_dir)),
            "walk accepted or descended into {nested_dir:?} after expiry: {accepted_paths:?}"
        );
        assert!(
            filtered_paths
                .iter()
                .all(|path| !path.starts_with(&nested_dir) || path == &nested_dir),
            "walk descended into {nested_dir:?} after expiry: {filtered_paths:?}"
        );
    }

    #[test]
    fn inspect_stats_unchanged_root_keeps_two_fresh_stat_passes() {
        let root = tempfile::tempdir().unwrap();
        for name in ["lib.rs", "README.md", "app.ts", "unsupported.xyz"] {
            std::fs::write(root.path().join(name), "fixture").unwrap();
        }
        INSPECT_STAT_CALLS.with(|count| count.set(0));
        let initial = capture_inspect_root_stats_until(root.path(), None).unwrap();
        let final_stats = capture_inspect_root_stats_until(root.path(), None).unwrap();
        assert_eq!(initial, final_stats);
        assert_eq!(initial.0.len(), 3);
        assert_eq!(INSPECT_STAT_CALLS.with(std::cell::Cell::get), 6);
    }

    #[test]
    fn inspect_test_delay_holds_until_elapsed() {
        let started = Instant::now();
        wait_inspect_test_delay(
            Duration::from_millis(60),
            InspectRequestDeadline::new(Duration::from_secs(5), Duration::ZERO),
            None,
        );
        assert!(started.elapsed() >= Duration::from_millis(60));
    }

    #[test]
    fn inspect_test_delay_wakes_on_cancellation() {
        let token = crate::executor::JobCancellation::new();
        let worker_token = token.clone();
        let (started_tx, started_rx) = mpsc::sync_channel(1);
        let (done_tx, done_rx) = mpsc::sync_channel(1);
        let worker = std::thread::spawn(move || {
            started_tx.send(()).unwrap();
            wait_inspect_test_delay(
                Duration::from_secs(30),
                InspectRequestDeadline::new(Duration::from_secs(60), Duration::ZERO),
                Some(&worker_token),
            );
            done_tx.send(()).unwrap();
        });
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(done_rx.recv_timeout(Duration::from_millis(60)).is_err());
        token.request_cancel();
        done_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("cancellation must wake the hold");
        worker.join().unwrap();
    }

    #[test]
    fn inspect_test_delay_obeys_request_budget() {
        let started = Instant::now();
        wait_inspect_test_delay(
            Duration::from_secs(30),
            InspectRequestDeadline::new(Duration::from_millis(60), Duration::ZERO),
            None,
        );
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn deferred_preflight_uses_one_terminal_poll_response() {
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        ));
        let request: RawRequest = serde_json::from_value(serde_json::json!({
            "id": "inspect-preflight",
            "command": "inspect"
        }))
        .expect("request parses");
        let mut deferred = match handle_inspect_deferred(&request, Arc::clone(&ctx)) {
            DispatchOutcome::Deferred(pending) => pending,
            DispatchOutcome::Immediate(_) => panic!("inspect must use the deferred seam"),
        };
        let response = (deferred.poll)(&ctx).expect("preflight terminal response");
        assert!(!response.success);
        assert!(response.data.get("failed_phase").is_none());
        assert_eq!(response.data["failure_reason"], "root_resolution_failed");
        assert!(
            (deferred.poll)(&ctx).is_none(),
            "terminal response must be emitted once"
        );
    }

    #[test]
    fn inspect_reply_unknown_category_is_an_argument_error() {
        for sections in [
            serde_json::json!("summary"),
            serde_json::json!(["file_size"]),
        ] {
            check_inspect_argument_reply(
                serde_json::json!({"sections": sections}),
                "Accepted sections: diagnostics, metrics, todos, dead_code, unused_exports, duplicates, cycles, complexity, all",
            );
        }
    }

    #[test]
    fn inspect_reply_stringified_scope_array_is_an_argument_error() {
        let params = serde_json::json!({"scope": " [\"src/lib.rs\", \"src/main.rs\"] "});
        let expected =
            "scope accepts one path string or a JSON array of paths; pass the array without quotes";
        let dir = tempfile::tempdir().unwrap();
        let translated = crate::subc_translate::subc_translate("inspect", &params, dir.path())
            .expect("translate inspect arguments");
        check_inspect_argument_reply(params, expected);
        check_inspect_argument_reply(Value::Object(translated.args), expected);
    }

    fn check_inspect_argument_reply(mut params: Value, expected: &str) {
        let dir = tempfile::tempdir().unwrap();
        let ctx = deferred_test_context(dir.path());
        params["id"] = serde_json::json!("inspect-arguments");
        params["command"] = serde_json::json!("inspect");
        let req: RawRequest = serde_json::from_value(params).unwrap();
        let blocking = handle_inspect_tool_call(&req, &ctx);
        let deferred = match handle_inspect_deferred(&req, Arc::clone(&ctx)) {
            DispatchOutcome::Deferred(mut pending) => (pending.poll)(&ctx).unwrap(),
            DispatchOutcome::Immediate(response) => response,
        };
        for response in [blocking, deferred] {
            let text = crate::subc_format::format_inspect_for_test(&response);
            assert!(!response.success, "{text}");
            assert!(text.contains(expected), "{text}");
            assert!(!text.contains("Retry aft_inspect"), "{text}");
            assert_eq!(response.data["code"], "invalid_request");
            assert!(response.data.get("inspect_terminal").is_none());
        }
    }

    fn deferred_test_context(root: &Path) -> Arc<AppContext> {
        let mut config = crate::config::Config::default();
        config.project_root = Some(root.to_path_buf());
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            config,
        ));
        ctx.set_harness(crate::harness::Harness::Opencode);
        ctx
    }

    fn inspect_request(id: &str) -> RawRequest {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "command": "inspect"
        }))
        .expect("request parses")
    }

    fn wait_for_pending_terminal(pending: &mut PendingResponse, ctx: &AppContext) -> Response {
        let deadline = Instant::now() + Duration::from_secs(60);
        loop {
            if let Some(response) = (pending.poll)(ctx) {
                return response;
            }
            assert!(Instant::now() < deadline, "inspect terminal timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn deferred_inspect_respects_caller_reply_deadline() {
        let _serial = deferred_inspect_test_lock();
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("note.txt"), "hello\n").unwrap();
        let ctx = deferred_test_context(root.path());
        let (started_rx, _release_tx) =
            install_deferred_inspect_body_gate_for_request_for_test("inspect-client-deadline");
        // Hold producer work independently of host speed; the injected clock,
        // not a real 250ms worker deadline, drives the reply cutoff below.
        let started = Instant::now() + Duration::from_secs(60);
        let clock = Arc::new(Mutex::new(started));
        let now = Arc::clone(&clock);
        let wake = crate::response_finalize::DeferredResponseWake::default();
        let _wake = wake.install();
        let request = serde_json::from_value(serde_json::json!({
            "id":"inspect-client-deadline", "command":"inspect", "sections":["todos"], "scope":"note.txt"
        })).unwrap();
        let DispatchOutcome::Deferred(mut pending) = handle_inspect_deferred_with_clock(
            &request,
            ctx.clone(),
            false,
            Some(started + Duration::from_millis(500)),
            None,
            move || *now.lock().unwrap(),
        ) else {
            panic!("inspect must defer");
        };
        started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!((pending.poll)(&ctx).is_none());
        *clock.lock().unwrap() = started + Duration::from_millis(250);
        let response =
            (pending.poll)(&ctx).expect("reply deadline must retain its terminal reserve");
        assert_eq!(response.data["inspect_terminal"], "partial", "{response:?}");
        assert_eq!(response.data["complete"], false);
        assert!((pending.poll)(&ctx).is_none(), "only one terminal reply");
        let cleanup_deadline = Instant::now() + Duration::from_secs(30);
        while wake.generation() == 0 {
            assert!(
                Instant::now() < cleanup_deadline,
                "inspect ignored cancellation"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn scoped_in_root_inventory_timeout_reports_lower_bound_and_gap() {
        let temp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(temp.path());
        std::fs::write(root.join("main.ts"), "export const main = 1;").unwrap();
        let roots = vec![root.clone()];
        let scope = JobScope::from_roots(root.clone(), roots.clone());
        let (files, complete) =
            scoped_in_root_files(&root, &roots, &scope, Some(Instant::now()), None);
        let count = files.len();
        assert_eq!((count, complete), (0, false));
        let snapshot = fresh_payload_tests::snapshot();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            Config::default(),
        );
        let payload = build_inspect_payload(
            &snapshot,
            &fresh_payload_tests::fresh_payloads_for_all_categories(),
            &Sections::summary_only(),
            20,
            &ctx,
            Some((&roots, count as u64, complete)),
        );
        assert_eq!(payload["complete"], false, "{payload:#}");
        assert_eq!(payload["scope_files_complete"], false, "{payload:#}");
        assert!(
            payload.get("no_files_matched_scope").is_none(),
            "{payload:#}"
        );
        assert!(
            payload["text"]
                .as_str()
                .unwrap()
                .contains("at least 0 files (file walk incomplete)"),
            "{payload:#}"
        );
        assert!(
            payload["gaps"].as_array().unwrap().iter().any(|gap| {
                gap["kind"] == "analysis_incomplete" && gap["producer"] == "scoped file walk"
            }),
            "{payload:#}"
        );
    }

    #[test]
    fn scoped_in_root_inventory_does_not_realpath_each_file() {
        const FILE_COUNT: usize = 32;

        let temp = tempfile::tempdir().expect("temp root");
        let root = std::fs::canonicalize(temp.path()).expect("canonical root");
        let scope_root = root.join("src");
        std::fs::create_dir_all(&scope_root).expect("create source directory");
        for index in 0..FILE_COUNT {
            let file = scope_root.join(format!("file-{index}.ts"));
            std::fs::write(&file, "export const value = 1;\n").expect("write source file");
        }
        let scope_roots = vec![scope_root];
        let scope = JobScope::from_roots(root.clone(), scope_roots.clone());

        crate::path_identity::CANONICALIZE_CALLS.with(|calls| {
            *calls.borrow_mut() = Some(Vec::new());
        });
        let (files, complete) = scoped_in_root_files(&root, &scope_roots, &scope, None, None);
        let canonicalized = crate::path_identity::CANONICALIZE_CALLS.with(|calls| {
            calls
                .borrow_mut()
                .take()
                .expect("canonicalization capture was armed")
        });

        assert_eq!((files.len(), complete), (FILE_COUNT, true));
        assert!(
            canonicalized.len() < FILE_COUNT,
            "canonicalized {} paths for {FILE_COUNT} in-root files: {canonicalized:?}",
            canonicalized.len()
        );
        assert!(
            canonicalized.iter().all(|path| !files.contains(path)),
            "an in-root source file was realpathed: {canonicalized:?}"
        );
    }

    #[test]
    fn standalone_shutdown_cancels_detached_inspect_before_phase_deadline() {
        let _serial = deferred_inspect_test_lock();
        let root = tempfile::tempdir().expect("temp root");
        std::fs::write(root.path().join("main.rs"), "fn main() {}\n").expect("fixture");
        let ctx = deferred_test_context(root.path());
        let request = inspect_request("inspect-standalone-cancel");
        let (started_rx, _release_tx) =
            install_deferred_inspect_body_gate_for_request_for_test(&request.id);
        let pending = match handle_inspect_deferred(&request, Arc::clone(&ctx)) {
            DispatchOutcome::Deferred(pending) => pending,
            DispatchOutcome::Immediate(_) => panic!("inspect must defer"),
        };
        // The detached inspect blocks at the gate until released, so a slow
        // (loaded) runner can only make it arrive late; 30 s still bounds a hang.
        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("detached inspect reaches body gate");

        let mut registry = crate::response_finalize::PendingResponses::default();
        registry
            .register(pending)
            .unwrap_or_else(|_| panic!("pending request id must be unique"));
        let shutdown = registry.drain_on_shutdown_with(&ctx);
        assert_eq!(shutdown.len(), 1);
        assert_eq!(
            shutdown[0].response.data["failure_reason"],
            "daemon_shutdown"
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        while deferred_inspect_root_count_for_test(&ctx) != 0 {
            assert!(
                Instant::now() < deadline,
                "detached inspect ignored shutdown cancellation"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn scoped_diagnostics_swift_ignores_mid_call_edits_outside_scope() {
        use aft_engine::context::external_checkouts::ProjectFolderReaders;

        let _serial = deferred_inspect_test_lock();
        let parent = tempfile::tempdir().unwrap();
        let root = parent.path().join("project");
        let sibling = parent.path().join("sibling");
        std::fs::create_dir(&root).unwrap();
        std::fs::create_dir(&sibling).unwrap();
        let unrelated = root.join("README.md");
        let swift = sibling.join("HostedTests.swift");
        let script = root.join(".cortexkit/scripts/check.sh");
        std::fs::create_dir_all(script.parent().unwrap()).unwrap();
        std::fs::write(&swift, "func example() {}\n").unwrap();
        std::fs::write(&script, "#!/bin/bash\nexit 0\n").unwrap();
        let ctx = deferred_test_context(&root);
        let root = crate::path_identity::canonicalize_normalized(&root);
        let sibling = crate::path_identity::canonicalize_normalized(&sibling);
        ctx.set_canonical_cache_root(root.clone());
        let mut folders = ProjectFolderReaders::default();
        folders.record_approved(
            &root,
            "approved",
            &sibling,
            aft_base::dir_identity::dir_identity(&sibling).unwrap(),
        );
        ctx.app().publish_project_folder_readers(folders);
        assert_eq!(ctx.approved_project_folders("approved"), vec![sibling]);
        for (session, scope, label, file_to_edit) in [
            ("not-approved", &swift, "Swift", &unrelated),
            ("approved", &swift, "Swift", &unrelated),
            ("not-approved", &script, "Bash", &unrelated),
            ("approved", &swift, "Swift", &swift),
            ("not-approved", &script, "Bash", &script),
        ] {
            std::fs::write(&unrelated, "# Before\n").unwrap();
            let mut request = inspect_request("inspect-diagnostics-unrelated-edit");
            request.session_id = Some(session.into());
            request.params = serde_json::json!({"scope": scope, "sections": "diagnostics"});
            let (entered, release) =
                install_deferred_inspect_body_gate_for_request_for_test(&request.id);
            let DispatchOutcome::Deferred(mut pending) =
                handle_inspect_deferred(&request, Arc::clone(&ctx))
            else {
                panic!("inspect must defer");
            };
            entered
                .recv_timeout(Duration::from_secs(30))
                .expect("inspect captured its initial files");
            std::fs::write(
                file_to_edit,
                "// The file changed during this inspect request\n",
            )
            .unwrap();
            release.send(()).unwrap();
            let response = wait_for_pending_terminal(&mut pending, &ctx);
            if file_to_edit == scope {
                assert_eq!(
                    response.data["inspect_terminal"], "interrupted",
                    "{response:?}"
                );
                continue;
            }
            assert_eq!(response.data["inspect_terminal"], "partial", "{response:?}");
            let text = response.data["text"].as_str().unwrap();
            assert!(
                text.starts_with(&format!("PARTIAL: {label} wasn't checked for errors")),
                "{text}"
            );
        }
    }

    #[test]
    fn final_stat_verification_rejects_mid_wait_mutation_without_watcher_delivery() {
        let _serial = deferred_inspect_test_lock();
        let root = tempfile::tempdir().expect("temp root");
        let file = root.path().join("README.md");
        std::fs::write(&file, "# Before\n").expect("fixture");
        let ctx = deferred_test_context(root.path());
        let request = inspect_request("inspect-mid-wait-mutation");
        let (started_rx, release_tx) =
            install_deferred_inspect_body_gate(Some(request.id.clone()), true);
        let mut pending = match handle_inspect_deferred(&request, Arc::clone(&ctx)) {
            DispatchOutcome::Deferred(pending) => pending,
            DispatchOutcome::Immediate(_) => panic!("inspect must defer"),
        };
        started_rx
            .recv_timeout(Duration::from_secs(30))
            .expect("inspect captured its pre-wait stat snapshot");
        // No watcher drain runs in this test. The direct terminal stat proof must
        // therefore detect the mutation even though diagnostic reports were not
        // marked stale by watcher delivery.
        std::fs::write(&file, "# Changed while waiting\n").expect("mutate fixture");
        release_tx.send(()).expect("release inspect body");

        let response = wait_for_pending_terminal(&mut pending, &ctx);
        assert_eq!(response.data["inspect_terminal"], "interrupted");
        assert!(response.data["completed_phases"]
            .as_array()
            .is_some_and(|phases| phases
                .iter()
                .all(|phase| phase["id"] != "stat_verification")));
    }

    #[cfg(unix)]
    #[test]
    fn inspect_freshness_progress_rejects_manifest_fifo_replacements() {
        use std::os::unix::ffi::OsStrExt;

        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("source.ts"), "let value = 1;").unwrap();
        let manifest = root.path().join("package.json");
        std::fs::write(&manifest, "{}").unwrap();
        let (finished, result) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            INSPECT_STAT_CALLS.with(|count| count.set(0));
            let replaced = std::sync::atomic::AtomicBool::new(false);
            let snapshot = capture_inspect_root_stats_while(
                root.path(),
                None,
                move || {
                    // Replace only after inventory collection and source stats,
                    // so the manifest's old regular-file admission cannot help.
                    if INSPECT_STAT_CALLS.with(|count| count.get() > 0)
                        && !replaced.swap(true, std::sync::atomic::Ordering::Relaxed)
                    {
                        std::fs::remove_file(&manifest).unwrap();
                        let name = std::ffi::CString::new(manifest.as_os_str().as_bytes()).unwrap();
                        // SAFETY: name is a live, NUL-terminated path and the mode is valid.
                        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
                    }
                    true
                },
                || "unexpected verification timeout".into(),
            );
            let _ = finished.send(snapshot.map(|_| ()));
        });
        // An unscoped worker lets a regressed FIFO open fail this bounded wait
        // rather than hanging an implicit join during assertion unwinding.
        let error = result
            .recv_timeout(Duration::from_secs(30))
            .expect("manifest verification waited for a FIFO writer")
            .unwrap_err();
        worker.join().unwrap();
        assert!(error.contains("failed to stat"), "{error}");
        assert!(error.contains("not a regular file"), "{error}");
    }

    #[test]
    fn inspect_final_stat_verification_fences_shared_manifest_membership_and_contents() {
        let root = tempfile::tempdir().unwrap();
        let initial = capture_inspect_root_stats_until(root.path(), None).unwrap();
        let manifest = root.path().join("package.json");
        std::fs::write(&manifest, "{\"main\":\"one.js\"}").unwrap();
        let added = capture_inspect_root_stats_until(root.path(), None).unwrap();
        assert_ne!(initial, added);
        let mtime =
            filetime::FileTime::from_last_modification_time(&std::fs::metadata(&manifest).unwrap());
        std::fs::write(&manifest, "{\"main\":\"two.js\"}").unwrap();
        filetime::set_file_mtime(&manifest, mtime).unwrap();
        let changed = capture_inspect_root_stats_until(root.path(), None).unwrap();
        assert_ne!(
            added, changed,
            "same-size, same-mtime manifest edits are fenced"
        );
        std::fs::remove_file(&manifest).unwrap();
        assert_eq!(
            initial,
            capture_inspect_root_stats_until(root.path(), None).unwrap()
        );
    }

    /// Windows records no change time, so this edit stays unseen there.
    #[cfg(unix)]
    #[test]
    fn inspect_final_stat_verification_sees_a_source_edit_that_keeps_size_and_time() {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("lib.rs");
        std::fs::write(&source, "fn alpha() {}\n").unwrap();
        let mtime = filetime::FileTime::from_unix_time(1_700_000_000, 0);
        filetime::set_file_mtime(&source, mtime).unwrap();
        let initial = capture_inspect_root_stats_until(root.path(), None).unwrap();
        std::fs::write(&source, "fn gamma() {}\n").unwrap();
        filetime::set_file_mtime(&source, mtime).unwrap();
        assert_ne!(
            initial,
            capture_inspect_root_stats_until(root.path(), None).unwrap()
        );
    }

    #[test]
    fn terminal_builder_uses_one_phase_shape_for_all_outcomes() {
        let log = InspectPhaseLog::for_request("inspect-terminal-shapes");
        log.start(InspectPhaseEntry::category(
            InspectPhaseId::StatVerification,
            InspectCategory::DeadCode,
        ))
        .complete();
        let fresh = build_inspect_terminal(
            "inspect-terminal-shapes",
            &log,
            InspectTerminal::Fresh(serde_json::json!({}), Sections::summary_only()),
        );
        assert_eq!(
            fresh.data["wait_stamp"]["phases"][0]["id"],
            "stat_verification"
        );
        let (interrupted, log_lines) = crate::logging::capture_log_lines(|| {
            build_inspect_terminal(
                "inspect-terminal-shapes",
                &log,
                InspectTerminal::Interrupted("cancelled in test"),
            )
        });
        assert_eq!(log_lines.len(), 1, "{log_lines:?}");
        assert!(
            log_lines[0]
                .contains("request_id=\"inspect-terminal-shapes\" reason=cancelled in test"),
            "{log_lines:?}"
        );
        assert_eq!(
            interrupted.data["completed_phases"][0]["category"],
            "dead_code"
        );
        let failed = build_inspect_terminal(
            "inspect-terminal-shapes",
            &log,
            InspectTerminal::PhaseFailed {
                failed_phase: None,
                failure_reason: "missing_executable",
                failure_detail: None,
            },
        );
        assert_eq!(
            failed.data["completed_phases"][0]["id"],
            "stat_verification"
        );
        assert!(failed.data.get("failed_phase").is_none());
    }

    fn diagnostics_payload(diagnostics: Value) -> Value {
        serde_json::json!({"summary": {"diagnostics": diagnostics}, "text": "body"})
    }

    /// A completed request whose diagnostics are unknown for any producer is
    /// PARTIAL, never FRESH, and its reason names every producer the gaps
    /// attribute, from failure rows and from uncovered scoped files alike.
    #[test]
    fn unknown_diagnostics_make_the_terminal_partial_and_name_producers() {
        let log = InspectPhaseLog::for_request("inspect-partial-header");
        let payload = diagnostics_payload(serde_json::json!({
            "complete": false,
            "gaps": [
                {"kind": "failed_producer", "producer": "rust", "root": "spikes/x", "reason": "Failed to load workspaces."},
                {"kind": "failed_producer", "producer": "rust", "root": ".", "reason": "still indexing"},
                {"kind": "uncovered_file", "file": "a.ts", "reason": "no report", "cause": {"producer": "typescript", "root": ".", "reason": "x"}}
            ]
        }));
        let response = build_inspect_terminal(
            "inspect-partial-header",
            &log,
            InspectTerminal::Fresh(payload, Sections::summary_only()),
        );
        assert!(response.success);
        assert_eq!(response.data["inspect_terminal"], "partial");
        assert_eq!(
            response.data["partial_reason"],
            "diagnostics unknown: rust-analyzer @ spikes/x: Failed to load workspaces.; rust-analyzer @ .: still indexing; typescript @ .: x (1 file); retry aft_inspect."
        );
        assert!(response.data["wait_stamp"]["text"].is_string());
        let rendered = crate::subc_format::format_inspect_for_test(&response);
        assert_eq!(
            rendered.lines().next(),
            Some("PARTIAL: Rust and TypeScript weren't checked for errors (the checker gave no answer). Retry in about a minute. 1 more gap at the end.")
        );
    }

    #[test]
    fn authoritative_diagnostics_keep_the_terminal_fresh() {
        let log = InspectPhaseLog::for_request("inspect-fresh-header");
        let payload = diagnostics_payload(serde_json::json!({
            "errors": 0, "warnings": 0, "info": 0, "hints": 0, "items": []
        }));
        let response = build_inspect_terminal(
            "inspect-fresh-header",
            &log,
            InspectTerminal::Fresh(payload, Sections::summary_only()),
        );
        assert_eq!(response.data["inspect_terminal"], "fresh");
        assert!(response.data.get("partial_reason").is_none());
        let rendered = crate::subc_format::format_inspect_for_test(&response);
        assert!(!rendered.contains("PARTIAL"), "{rendered}");
    }

    #[test]
    fn writer_lease_deadline_has_a_named_terminal_reason() {
        let response = Response::error(
            "inspect-writer-timeout",
            "inspect_not_fresh",
            "dead_code failed: writer_lease_timeout: inspect writer lease deadline elapsed",
        );
        assert_eq!(inspect_failure_reason(&response), "writer_lease_timeout");
    }

    #[test]
    fn completed_tier2_result_survives_an_expired_wait_budget() {
        let (tx, rx) = std::sync::mpsc::channel();
        tx.send(JobOutcome::Fresh {
            payload: serde_json::json!({"count": 3}),
        })
        .unwrap();
        let manager = crate::inspect::InspectManager::new();
        let outcome = receive_tier2_completion_until(
            rx,
            &manager,
            InspectCategory::DeadCode,
            Instant::now(),
            None,
        )
        .unwrap();
        assert_eq!(outcome.payload().unwrap()["count"], 3);
    }

    #[test]
    fn blocking_tier2_wait_has_a_hard_phase_deadline() {
        let (_tx, rx) = std::sync::mpsc::channel();
        let manager = crate::inspect::InspectManager::new();
        let outcome = receive_tier2_completion_until(
            rx,
            &manager,
            InspectCategory::DeadCode,
            std::time::Instant::now() + Duration::from_millis(20),
            None,
        )
        .expect("deadline produces an honest failure");
        assert!(matches!(
            outcome,
            JobOutcome::Failed { message }
                if message.contains("inspect_phase_timeout")
                    && message.contains("tier2 dead_code aggregate")
                    && message.contains("builder_state=absent")
        ));
    }

    #[test]
    fn shared_request_deadline_returns_a_named_tier2_terminal_before_slow_work() {
        // The slow producer never completes on its own: it only sends after the
        // test releases it, so "returned before the slow work finished" is an
        // ordering proof rather than a wall-clock race on a loaded runner.
        let (tx, rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        std::thread::spawn(move || {
            let _ = release_rx.recv();
            let _ = tx.send(JobOutcome::Fresh {
                payload: serde_json::json!({}),
            });
        });
        let manager = crate::inspect::InspectManager::new();
        // Deadline selection is deterministic; the assertion must not measure
        // how soon a loaded runner schedules this thread after the wait.
        let deadline =
            InspectRequestDeadline::new(Duration::from_secs(30), Duration::from_millis(100));
        assert_eq!(
            deadline.terminal_at - deadline.work_at,
            Duration::from_millis(100),
            "deadline selection reserves terminal-response budget"
        );
        let phase_deadline = deadline.phase_deadline(Duration::from_millis(150));
        let outcome = receive_tier2_completion_until(
            rx,
            &manager,
            InspectCategory::DeadCode,
            phase_deadline,
            Some(deadline),
        )
        .expect("deadline produces an honest failure");
        assert!(matches!(
            outcome,
            JobOutcome::Failed { message } if message.contains("inspect_phase_timeout")
        ));
        let _ = release_tx.send(());

        let log = InspectPhaseLog::for_request("inspect-slow-tier2");
        let response = build_inspect_terminal(
            "inspect-slow-tier2",
            &log,
            request_deadline_terminal(
                Some(InspectPhaseEntry::category(
                    InspectPhaseId::Tier2Rescan,
                    InspectCategory::DeadCode,
                )),
                deadline,
            ),
        );
        assert_eq!(response.data["inspect_terminal"], "phase_failed");
        assert_eq!(response.data["failed_phase"], "tier2_rescan");
        assert_eq!(response.data["category"], "dead_code");
    }

    #[test]
    fn expired_request_does_not_start_tier2_rescan() {
        let root = tempfile::tempdir().expect("temp root");
        std::fs::write(root.path().join("main.rs"), "fn main() {}\n").expect("fixture");
        let ctx = deferred_test_context(root.path());
        let request = inspect_request("inspect-no-tier2-start");
        let phase_log = InspectPhaseLog::for_request(request.id.clone());
        let manager = ctx.inspect_manager();
        let starts_before = manager.reuse_start_count_for_test();
        let response = handle_inspect_payload(
            &request,
            &ctx,
            None,
            true,
            true,
            &[],
            &[],
            &[],
            &[],
            false,
            Some(&phase_log),
            Some(InspectRequestDeadline::new(Duration::ZERO, Duration::ZERO)),
            None,
            None,
            Vec::new(),
            None,
        );

        assert!(response.success);
        assert_eq!(response.data["complete"], false);
        assert!(response.data["gaps"]
            .as_array()
            .unwrap()
            .iter()
            .any(|gap| gap["kind"] == "analysis_incomplete"));
        assert_eq!(manager.reuse_start_count_for_test(), starts_before);
    }

    /// A dead-code pass still working out dead code at inspect's deadline is
    /// reported as pending on its own analysis, not on the call graph: the
    /// call graph was ready, and the first analysis of a checkout can take
    /// tens of seconds by itself.
    #[test]
    fn inspect_builder_timeout_is_pending_while_building() {
        let (_tx, rx) = std::sync::mpsc::channel();
        let manager = crate::inspect::InspectManager::new();
        manager.set_tier2_in_flight_for_test(InspectCategory::DeadCode, true);
        let outcome = receive_tier2_completion_until(
            rx,
            &manager,
            InspectCategory::DeadCode,
            std::time::Instant::now() + Duration::from_millis(20),
            None,
        )
        .expect("deadline produces an honest failure");
        assert!(matches!(outcome, JobOutcome::Fresh { payload }
            if payload == serde_json::json!({"status": "pending", "reason": "dead_code_building", "complete": false})));
    }

    /// A dead-code pass still waiting for its call graph at inspect's
    /// deadline (to be published, or to catch up with edits) is reported as
    /// waiting for the call graph.
    #[test]
    fn inspect_builder_timeout_names_the_call_graph_while_the_pass_waits_for_it() {
        let (_tx, rx) = std::sync::mpsc::channel();
        let manager = crate::inspect::InspectManager::new();
        manager.set_tier2_in_flight_for_test(InspectCategory::DeadCode, true);
        manager.set_dead_code_waiting_for_callgraph_for_test(true);
        let outcome = receive_tier2_completion_until(
            rx,
            &manager,
            InspectCategory::DeadCode,
            std::time::Instant::now() + Duration::from_millis(20),
            None,
        )
        .expect("deadline produces an honest failure");
        manager.set_dead_code_waiting_for_callgraph_for_test(false);
        assert!(matches!(outcome, JobOutcome::Fresh { payload }
            if payload == serde_json::json!({"status": "pending", "reason": "callgraph_building", "complete": false})));
    }

    #[test]
    fn inspect_cold_build_limiter_timeout_is_pending_then_ready() {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(dir.path());
        std::fs::write(
            root.join("main.ts"),
            "export function spare() { return 1; }\n",
        )
        .unwrap();
        let ctx = deferred_test_context(&root);
        ctx.update_config(|config| config.indexes.callgraph = true);
        // Dead code reads its call graph from the root's index-store
        // checkout, so the run can only complete once that graph is built.
        aft_engine::test_bridge::display_data::surfaces::serve_text_index_for_test(&ctx);
        let mut config = ctx.config().as_ref().clone();
        config.indexes.callgraph = true;
        let snapshot = InspectSnapshot::new(
            root.clone(),
            root.join(".aft-cache/inspect"),
            Arc::new(config),
            ctx.symbol_cache(),
        );
        let project_key = crate::root_identity::key::artifact_cache_key(&root);
        crate::root_cache::configure_artifact_access(&root, &project_key, false);
        let manager = ctx.inspect_manager();
        manager.read_dead_code_from_data_layer(
            &root,
            &ctx.data_checkout().expect("the index store binds the root"),
        );
        let limiter = crate::cold_build_limiter::test_limiter(1);
        manager.set_cold_build_limiter(limiter.clone());
        let request = crate::cold_build_limiter::ColdBuildAdmissionRequest::new(
            "held-test-slot",
            crate::cold_build_limiter::ColdBuildAdmissionClass::Maintenance,
        );
        let permit =
            crate::cold_build_limiter::try_acquire_classified_with_limiter(&limiter, &request)
                .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker_manager = manager.clone();
        let worker_snapshot = snapshot.clone();
        std::thread::spawn(move || {
            let outcome = worker_manager.tier2_run_with_reuse_blocking_fresh(
                worker_snapshot.clone(),
                InspectCategory::DeadCode,
                JobScope::for_project(worker_snapshot.project_root),
            );
            let _ = tx.send(outcome.clone());
            let _ = done_tx.send(outcome);
        });
        let admission_deadline = Instant::now() + Duration::from_secs(10);
        while !manager.dead_code_build_is_pending() {
            assert!(
                Instant::now() < admission_deadline,
                "builder was never admitted"
            );
            std::thread::yield_now();
        }
        let outcome = receive_tier2_completion_until(
            rx,
            &manager,
            InspectCategory::DeadCode,
            Instant::now() + Duration::from_millis(100),
            None,
        )
        .unwrap();
        assert_eq!(
            outcome
                .payload()
                .and_then(|payload| payload["status"].as_str()),
            Some("pending"),
            "{outcome:?}"
        );
        let mut payloads = InspectCategory::active()
            .iter()
            .map(|category| (*category, serde_json::json!({"count": 0})))
            .collect::<BTreeMap<_, _>>();
        payloads.insert(
            InspectCategory::DeadCode,
            outcome.payload().unwrap().clone(),
        );
        let payload =
            build_inspect_payload(&snapshot, &payloads, &Sections::all(), 100, &ctx, None);
        super::fresh_payload_tests::assert_no_banned_field(&payload);
        assert_eq!(
            payload["summary"]["dead_code"],
            serde_json::json!({
            "status": "pending", "reason": "dead_code_building", "complete": false})
        );
        assert_eq!(
            payload["scanner_state"]["pending_categories"],
            serde_json::json!(["dead_code"])
        );
        assert!(payload["details"].get("dead_code").is_none());
        assert!(
            done_rx.try_recv().is_err(),
            "held cold-build slot did not block the builder"
        );
        drop(permit);
        let completed = done_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(
            completed.payload().unwrap()["count"].is_u64(),
            "{completed:?}"
        );
        let later = manager.tier2_run_with_reuse_blocking(
            snapshot.clone(),
            InspectCategory::DeadCode,
            JobScope::for_project(root),
        );
        assert!(later.payload().unwrap()["count"].is_u64(), "{later:?}");
    }

    #[test]
    fn inspect_builder_state_refusal_uses_locked_failed_attempt_history() {
        let manager = crate::inspect::InspectManager::new();
        let unavailable = JobOutcome::Fresh {
            payload: aft_engine::test_bridge::search_misc::inspect::callgraph_unavailable_aggregate(
                0,
            ),
        };
        aft_engine::test_bridge::search_misc::record_tier2_attempt_outcome_for_test(
            &manager,
            InspectCategory::DeadCode,
            unavailable.clone(),
        );
        let first = manager.tier2_builder_state_detail(InspectCategory::DeadCode);
        let first_at = first
            .rsplit("first at ")
            .next()
            .and_then(|tail| tail.strip_suffix(')'))
            .expect("failed-attempt detail includes first-at unix time");
        for _ in 1..7 {
            aft_engine::test_bridge::search_misc::record_tier2_attempt_outcome_for_test(
                &manager,
                InspectCategory::DeadCode,
                unavailable.clone(),
            );
        }
        assert_eq!(
            manager.tier2_builder_state_detail(InspectCategory::DeadCode),
            format!("last attempt failed: callgraph_unavailable (attempt 7, first at {first_at})")
        );
    }

    #[test]
    fn callgraph_ready_phase_does_not_complete_when_builder_reports_unavailable() {
        let log = InspectPhaseLog::for_request("inspect-callgraph-ready-honesty");
        let callgraph_phase = log.start(InspectPhaseEntry::category(
            InspectPhaseId::CallgraphReady,
            InspectCategory::DeadCode,
        ));
        let tier2_phase = log.start(InspectPhaseEntry::category(
            InspectPhaseId::Tier2Rescan,
            InspectCategory::DeadCode,
        ));
        finish_tier2_phases(
            &JobOutcome::Fresh {
                payload:
                    aft_engine::test_bridge::search_misc::inspect::callgraph_unavailable_aggregate(
                        0,
                    ),
            },
            Some(callgraph_phase),
            Some(tier2_phase),
        );
        let (entries, _) = log.terminal_inputs();
        assert!(
            entries
                .iter()
                .all(|entry| entry.id != InspectPhaseId::CallgraphReady),
            "callgraph_ready must not complete when the builder aggregate is callgraph_unavailable: {entries:?}"
        );
    }

    #[test]
    fn inspect_builder_state_detail_uses_stable_honest_names() {
        assert_eq!(InspectBuilderState::Building.as_str(), "building");
        assert_eq!(
            InspectBuilderState::WaitingForCacheWriterLease.as_str(),
            "waiting_for_inspect_cache_writer_lease"
        );
        assert_eq!(
            InspectBuilderState::QueuedBehindColdBuilds.as_str(),
            "queued_behind_cold_builds"
        );
        assert_eq!(
            InspectBuilderState::GatedBySemanticSeed.as_str(),
            "gated_by_semantic_seed"
        );
        assert_eq!(
            InspectBuilderState::BuildDenied.as_str(),
            "build_denied (borrow-only)"
        );
        assert_eq!(InspectBuilderState::Absent.as_str(), "absent");
    }
}

//! Background task registry and shared task state.

mod agent_output;
mod artifact_access;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) mod by_name_guard;
mod child_exit;
mod compact_tasks;
mod completion;
mod database;
pub mod folder_wait;
mod foreground_wait;
mod garbage_collection;
mod kill;
mod launch;
mod legacy_adoption;
mod pipe_tail;
mod program_door_wait;
#[cfg(unix)]
mod program_starts;
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(crate) use program_door_wait::OpenProgramDoorWait;
pub use program_door_wait::ProgramDoorWait;
#[cfg(all(unix, feature = "test-support"))]
pub use program_starts::with_supervisor_for_test;
#[cfg(unix)]
mod saved_door_grants;
#[cfg(unix)]
pub use saved_door_grants::{SavedDoorGrants, SavedDoorStart};
mod recovery;
mod replay_memo;
mod scope_control;
mod session_cleanup;
mod status;
mod structured_output;
mod task_index;
mod task_poll;
mod terminal_output;
mod wake_sessions;
mod watch_delivery;
use artifact_access::canonical_artifact_root;
use child_exit::reap_piped_child;
pub(super) use child_exit::release_terminal_io_handles;
pub(in crate::bash_background) use child_exit::terminal_metadata_from_found_marker;
use child_exit::terminal_metadata_from_marker;
use child_exit::ReleaseIoHandlesOnExit;
#[cfg(test)]
use completion::completion_counts_for_text;
use completion::completion_matches_session;
use completion::completion_status_text;
#[cfg(test)]
use completion::token_count_u32;
#[cfg(test)]
use garbage_collection::persisted_gc_slots;
#[cfg(all(test, unix))]
use kill::kill_survivors_line;
use kill::live_descendants_summary;
use kill::live_descendants_unavailable;
use kill::pending_resource_stop_reason;
use kill::reclaim_root_paths_match;
use kill::KILL_IN_FLIGHT_WAIT;
#[cfg(any(test, windows))]
use launch::log_bash_spawn;
#[cfg(any(unix, test, feature = "test-support"))]
pub(crate) use launch::resolve_posix_shell;
pub use launch::scope_for_spawn;
#[cfg(unix)]
use launch::should_capture_pipeline_status;
pub use launch::with_ledger_spawn;
pub use launch::with_scope_spawn;
#[cfg(unix)]
use launch::LocalIdentityGate;
use launch::UncommittedLayout;
use launch::LEDGER_SPAWN;
use recovery::concurrently_replaced;
use recovery::restart_fate_unknown_reason;
use recovery::started_instant_from_unix_millis;
use recovery::task_bundle_is_absent;
use recovery::{skip_refused_task, skip_unread_task, sweep_keeps_unread_task};
use status::remote_job_id;
use status::terminal_db_row_snapshot;
use status::terminal_metadata_snapshot;
#[cfg(all(test, unix))]
pub(super) use task_index::format_background_slot_refusal;
use terminal_output::append_pipeline_warning;
#[cfg(test)]
use terminal_output::append_recovery_marker;
use terminal_output::completion_preview_pieces_for_cache;
use terminal_output::is_gh_structured_command;
use terminal_output::is_structured_body;
use terminal_output::normalize_piped_display_output;
use terminal_output::render_body_with_recovery_marker;
use terminal_output::render_compressed_with_recovery;
use terminal_output::render_raw_body_with_recovery_marker;
use terminal_output::restore_stream_endings;
use terminal_output::stream_endings;
use terminal_output::stream_starts_like_json;

use self::remote::RemoteOomKillText;
#[cfg(windows)]
use crate::agent_commands::WindowsChild as Child;
#[cfg(test)]
use crate::bash_background::scoped_tasks;
use crate::bash_background::{runner_notice_scheduler, TaskIdentityAuth};
#[cfg(unix)]
use crate::posix_spawn::Child;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
#[cfg(unix)]
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
#[cfg(any(test, feature = "test-support"))]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

#[cfg(unix)]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(all(unix, any(test, feature = "test-support")))]
#[path = "../root_reclaim_fixture.rs"]
pub(crate) mod root_reclaim_fixture;
#[cfg(all(test, unix))]
#[path = "../root_reclaim_tests.rs"]
pub(crate) mod root_reclaim_tests;

use crate::db::DbMutex;
use serde::Serialize;

use crate::bash_permissions::PermissionAsk;
use crate::compress::caps::DropClass;
use crate::compress::single_top_level_pipeline;
use crate::compress::CompressionResult;
use crate::db::compression_events::CompressionAggregateCache;
use crate::harness::Harness;
use crate::list_envelope::ListEnvelope;
#[cfg(test)]
use crate::protocol::BashLongRunningFrame;
use crate::protocol::{BashCompletedFrame, BashPatternMatchFrame, PushFrame};
use crate::sandbox_spawn::SpawnPlan;
use aft_base::progress_sender::SharedProgressSender;

use super::buffer::{combine_streams, BgBuffer, DiskTruncation, StreamKind, TokenCountInput};
use super::output::{
    completion_preview_threshold, COMPRESS_INPUT_CAP_BYTES, COMPRESS_INPUT_HEAD_BYTES,
    COMPRESS_INPUT_TAIL_BYTES, FINAL_OUTPUT_BODY_CAP_BYTES, RAW_PASSTHROUGH_CAP_BYTES,
    RAW_PASSTHROUGH_HEAD_BYTES, RAW_PASSTHROUGH_TAIL_BYTES, RUNNING_OUTPUT_PREVIEW_BYTES,
    STRUCTURED_OUTPUT_CAP_BYTES,
};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::persistence::door_result_storage;
use super::persistence::{
    allocate_task_layout, delete_resolved_task, delete_task_bundle,
    delete_task_bundle_with_legacy_harness_root, discover_task_ids, is_task_layout_not_found,
    open_task_artifact, quarantine_invalid_entry, quarantine_task_layout, read_exit_marker,
    read_task_at, resolve_task_layout, resolve_uninitialized_task_layout, session_tasks_dir,
    uninitialized_layout_is_recent, unix_millis, update_task_at, validate_task_id,
    write_kill_marker_if_absent, write_task_at, BgMode, ExitMarker, PersistedTask, ResolvedTask,
    TaskArtifact, TaskIoHandles, TaskPaths,
};
#[cfg(windows)]
use super::process::terminate_pid;
use super::process::{
    is_process_alive, is_recorded_process_alive, live_command_members, live_process_group_members,
    GroupListing, LiveDescendant, LiveDescendantsUnavailable, ProcessIdentity,
};
use super::pty_process::spawn_pty_for_command;
#[cfg(target_os = "linux")]
use super::pty_process::PTY_SCOPE_RETRY;
use super::pty_runtime::PtyRuntime;
use super::watches::{
    PatternMatch, WatchPattern, WatchRegistry, WATCH_TARGET_ERASED_CONTEXT,
    WATCH_TARGET_ERASED_TEXT, WATCH_TASK_EXIT_TEXT,
};
use super::{counted_mutex::CountedMutex, BashHintNames, BgTaskInfo, BgTaskStatus};
use crate::db::bash_tasks::BashTaskRow;
use crate::db::bash_watches::BashPatternWatchRow;
mod composition;
mod git_blob;
mod journal_tasks;
pub use journal_tasks::find_journal_tasks;
mod recovered_output;
mod saved_delivery;
mod saved_task_file;
mod saved_task_scan;
mod session_stop;
use session_stop::scope_remote_cancel;
pub use session_stop::{SessionStopEntry, SessionStopKind, SessionStopOutcome, SessionStopTask};
#[path = "../secret_custody.rs"]
mod secret_custody;
mod terminal_preview;
mod terminal_reply;
#[path = "../terminal_transition.rs"]
mod terminal_transition;
use saved_delivery::list_delivery_gaps;
#[cfg(test)]
use secret_custody::AFTER_PROXY_REGISTRATION;
use secret_custody::{SecretLaunchGuard, SecretLines};
use terminal_preview::append_bash_output_envelope;
mod census;
#[cfg(all(test, unix))]
mod compact_tasks_tests;
mod live_delivery;
mod live_process_count;
mod task_records;
pub use census::registry_owner_memory;
use live_delivery::LiveDelivery;
pub use live_delivery::RouteDeliverySessions;

#[path = "../display_bodies.rs"]
mod display_bodies;
mod display_finish;
#[path = "../recovery_hints.rs"]
mod recovery_hints;
pub(super) use recovery_hints::is_recovery_marker;
use recovery_hints::{recovery_marker, structured_output_pointer};
#[path = "../lifecycle_scope.rs"]
mod lifecycle_scope;
#[path = "../scope_runtime.rs"]
mod scope_runtime;
#[path = "../scope_spawn.rs"]
mod scope_spawn;
#[path = "../withdraw_liveness.rs"]
mod withdraw_liveness;
use scope_spawn::{
    attach_sandbox_metadata, spawn_detached_child, write_unenforced_sandbox_warning,
};
#[cfg(windows)]
#[path = "../windows_piped_spawn.rs"]
mod windows_piped_spawn;

#[derive(Debug)]
pub enum RegistryError {
    TaskNotFound(String),
    TaskLimit(String),
    StartupDeadline(String),
    /// The process was created, so the command may have run before AFT gave up.
    AfterStart(String),
    /// AFT asked the build server to stop the job, and the server has not
    /// confirmed yet. `snapshot` is the task as it was when the wait ended.
    CancelPending {
        message: String,
        snapshot: Box<BgTaskSnapshot>,
    },
    Operation(String),
}

impl RegistryError {
    pub fn is_missing_task(&self) -> bool {
        matches!(self, Self::TaskNotFound(_))
    }
}

impl std::fmt::Display for RegistryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TaskNotFound(id) => write!(f, "background task not found: {id}"),
            Self::TaskLimit(message)
            | Self::StartupDeadline(message)
            | Self::AfterStart(message)
            | Self::CancelPending { message, .. }
            | Self::Operation(message) => f.write_str(message),
        }
    }
}

impl From<String> for RegistryError {
    fn from(message: String) -> Self {
        Self::Operation(message)
    }
}

impl From<&str> for RegistryError {
    fn from(message: &str) -> Self {
        Self::Operation(message.into())
    }
}

/// Default timeout for background bash tasks: 30 minutes.
/// Agents can override per-call via the `timeout` parameter (in ms); see
/// [`super::HardKill`].
pub const DEFAULT_BG_TIMEOUT: Duration = Duration::from_secs(30 * 60);

/// The call-ledger key a task created on this thread now would be linked to.
// Only the test-support bridge reads this; no test in this crate calls it
// directly, so plain test builds leave it unused.
#[cfg(feature = "test-support")]
pub(crate) fn ledger_spawn_for_test() -> Option<crate::db::call_ledger::Key> {
    LEDGER_SPAWN.with(|slot| slot.borrow().clone())
}

/// How far past the last written hard-kill limit a renewal must reach before
/// it is written to the task's record (see `BgTaskRegistry::renew_hard_kill`).
pub(crate) const RENEWAL_PERSIST_STEP_MS: u64 = 60_000;
pub(super) const PERSISTED_GC_GRACE: Duration = Duration::from_secs(24 * 60 * 60);
const QUARANTINE_GC_GRACE: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// Bounded retries keep transient file locks from losing task history forever.
const FINISHED_DELETE_MAX_ATTEMPTS: usize = 5;

const TOKENIZE_CAP_BYTES_PER_STREAM: usize = 128 * 1024;
pub const ROOT_RECLAIMED_REASON: &str = "root_reclaimed";
/// The line a task's text and completion notice carry when processes in its
/// group are still running after AFT's kill. `{count}` is "1 process" or
/// "N processes", `{verb}` agrees with it ("is" / "are"), and `{processes}`
/// lists them as "pid P, user U, `command`" joined by "; ".
pub(crate) const KILL_SURVIVORS_LINE: &str = "{count} survived the kill and {verb} still running: {processes}. AFT cannot signal processes owned by another user.";
/// Added to a task's text and completion notice when the check of its group
/// could not read every process, so survivors may be missing from the list.
pub(crate) const INCOMPLETE_LISTING_NOTE: &str =
    "AFT could not read every process in the task's group, so others may also be running.";

/// Status reason of a task killed because its caller withdrew the call.
pub const WITHDRAWN_REASON: &str = "withdrawn";
pub const SCOPE_REVOKED_REASON: &str = "scope_revoked";
pub(crate) const OWNER_PAUSED_REASON: &str = "paused_by_owner";
/// Status reason of a task a codemode program started, killed because the
/// daemon confirmed the program's run scope ended.
pub const RUN_ENDED_REASON: &str = "run_ended";

pub use kill_state::{person_stop_label, scope_end_label, ShellStop, STOPPED_BY_PERSON_REASON};
#[path = "../folder_grants.rs"]
pub mod folder_grants;
#[path = "../local_edits.rs"]
pub(crate) mod local_edits;
#[path = "../remote.rs"]
pub mod remote;
#[path = "../return_files.rs"]
pub mod return_files;

#[path = "../runon_capture.rs"]
pub(crate) mod runon_capture;
pub(crate) const LINUX_SCOPE_ENV: &str = "AFT_INTERNAL_LINUX_SCOPE";

#[cfg(all(unix, any(test, feature = "test-support")))]
thread_local! {
    static MEMORY_PREPARE_GATE_FOR_TEST: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(unix, any(test, feature = "test-support")))]
fn with_memory_prepare_gate_for_test<R>(
    gate: impl FnOnce() + 'static,
    run: impl FnOnce() -> R,
) -> R {
    struct Restore(Option<Box<dyn FnOnce()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            MEMORY_PREPARE_GATE_FOR_TEST.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore =
        Restore(MEMORY_PREPARE_GATE_FOR_TEST.with(|slot| slot.replace(Some(Box::new(gate)))));
    run()
}

#[cfg(test)]
thread_local! {
    static GC_AFTER_START_FOR_TEST: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
fn with_gc_after_start_for_test<R>(hook: impl FnOnce() + 'static, run: impl FnOnce() -> R) -> R {
    struct Restore(Option<Box<dyn FnOnce()>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            GC_AFTER_START_FOR_TEST.with(|slot| *slot.borrow_mut() = self.0.take());
        }
    }
    let _restore = Restore(GC_AFTER_START_FOR_TEST.with(|slot| slot.replace(Some(Box::new(hook)))));
    run()
}

/// Bound the ConPTY close/output drain after the child has exited. A stuck
/// conhost or reader must not keep the task running forever or claim that all
/// output was captured.
#[cfg(any(windows, test, feature = "test-support"))]
const PTY_OUTPUT_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);

#[cfg(any(windows, test, feature = "test-support"))]
enum PtyOutputDrainPoll {
    Pending,
    Ready,
    Incomplete(&'static str),
}

/// Longest a completion notice waits for a process-group check another caller
/// has started. The check is one listing of the group, normally milliseconds.
const FIRST_GROUP_SAMPLE_WAIT: Duration = Duration::from_secs(2);

#[cfg(all(test, unix))]
pub(crate) static TERM_ONLY_KILL_TASKS: std::sync::OnceLock<
    Mutex<std::collections::HashSet<String>>,
> = std::sync::OnceLock::new();
#[cfg(all(test, unix))]
static KILL_SETTLEMENT_NOTICES: std::sync::OnceLock<
    Mutex<HashMap<String, crossbeam_channel::Sender<()>>>,
> = std::sync::OnceLock::new();
#[cfg(all(test, unix))]
thread_local! {
    static KILL_SETTLEMENT_TEST_NOW: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
    static KILL_SETTLEMENT_TEST_SAMPLES: std::cell::RefCell<Option<Arc<Mutex<KillSettlementTestSamples>>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(all(test, unix))]
struct KillSettlementTestSamples {
    pgid: Option<i32>,
    count: usize,
    recent: [String; 8],
}

#[cfg(all(test, unix))]
impl KillSettlementTestSamples {
    fn record(&mut self, pgid: i32, sample: String) {
        self.pgid = Some(pgid);
        self.recent.rotate_left(1);
        self.recent[7] = sample;
        self.count += 1;
    }

    fn diagnostic(&self) -> String {
        let processes = std::process::Command::new("ps")
            .args(["-axo", "pid,ppid,pgid,state,command"])
            .output()
            .map(|output| {
                String::from_utf8_lossy(&output.stdout)
                    .lines()
                    .filter(|line| {
                        line.split_whitespace()
                            .nth(2)
                            .and_then(|pgid| pgid.parse().ok())
                            == self.pgid
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
            .unwrap_or_else(|error| format!("ps failed: {error}"));
        format!(
            "settlement pgid={:?}, samples={}, last samples={:#?}\nprocess group:\n{processes}",
            self.pgid, self.count, self.recent
        )
    }
}

#[cfg(any(windows, test, feature = "test-support"))]
fn close_pty_master_off_thread(master: Option<Box<dyn portable_pty::MasterPty + Send>>) {
    let Some(master) = master else {
        return;
    };
    let spawned = std::thread::Builder::new()
        .name("aft-pty-close".to_owned())
        .spawn(move || drop(master));
    if let Err(error) = spawned {
        crate::slog_warn!("pty-close: could not close the pseudoconsole off-thread: {error}");
    }
}

/// Test gates that park a piped-task kill after it has published `Killing`
/// and released the state lock, before it signals, so a test can act while
/// the kill is in flight. Keyed by task id so parallel tests do not collide.
#[cfg(any(test, feature = "test-support"))]
struct KillSignalGate {
    reached: crossbeam_channel::Sender<()>,
    release: crossbeam_channel::Receiver<()>,
}

#[cfg(any(test, feature = "test-support"))]
static KILL_SIGNAL_GATES: std::sync::OnceLock<Mutex<HashMap<String, KillSignalGate>>> =
    std::sync::OnceLock::new();

// Park a terminal publisher after it releases the state lock but before it
// queues the completion. The channel pair is the same as the kill-signal gate.
#[cfg(any(test, feature = "test-support"))]
static TERMINAL_PUBLICATION_GATES: std::sync::OnceLock<Mutex<HashMap<String, KillSignalGate>>> =
    std::sync::OnceLock::new();

#[cfg(any(test, feature = "test-support"))]
static REHYDRATED_REGISTRATION_GATES: std::sync::OnceLock<Mutex<HashMap<String, KillSignalGate>>> =
    std::sync::OnceLock::new();

// Park a kill's post-kill group check after it has marked sampling as started
// and before it lists the group, so a test can let another publisher run in
// that window.
#[cfg(test)]
static GROUP_SAMPLE_GATES: std::sync::OnceLock<Mutex<HashMap<String, KillSignalGate>>> =
    std::sync::OnceLock::new();

#[cfg(all(test, unix))]
pub(crate) fn install_group_sample_gate_for_test(
    task_id: &str,
) -> (
    crossbeam_channel::Receiver<()>,
    crossbeam_channel::Sender<()>,
) {
    let (reached_tx, reached_rx) = crossbeam_channel::bounded(1);
    let (release_tx, release_rx) = crossbeam_channel::bounded(1);
    GROUP_SAMPLE_GATES
        .get_or_init(|| Mutex::new(HashMap::new()))
        .lock()
        .unwrap()
        .insert(
            task_id.to_string(),
            KillSignalGate {
                reached: reached_tx,
                release: release_rx,
            },
        );
    (reached_rx, release_tx)
}

#[cfg(test)]
fn wait_on_group_sample_gate_for_test(task_id: &str) {
    let gate = GROUP_SAMPLE_GATES
        .get()
        .and_then(|gates| gates.lock().unwrap().remove(task_id));
    if let Some(gate) = gate {
        let _ = gate.reached.send(());
        let _ = gate.release.recv_timeout(Duration::from_secs(30));
    }
}

#[cfg(any(test, feature = "test-support"))]
fn wait_on_rehydrated_registration_gate_for_test(task_id: &str) {
    let gate = REHYDRATED_REGISTRATION_GATES
        .get()
        .and_then(|gates| gates.lock().unwrap().remove(task_id));
    if let Some(gate) = gate {
        let _ = gate.reached.send(());
        let _ = gate.release.recv_timeout(Duration::from_secs(30));
    }
}

#[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
struct FinishedDeletePark {
    reached: crossbeam_channel::Sender<()>,
    release: crossbeam_channel::Receiver<()>,
}

#[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
static FINISHED_DELETE_PARKS: std::sync::OnceLock<Mutex<HashMap<String, FinishedDeletePark>>> =
    std::sync::OnceLock::new();

/// A task-specific deletion fence for integration tests. Dropping the fence
/// releases cleanup even if an assertion fails before the explicit release.
#[doc(hidden)]
#[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
pub struct FinishedDeleteGateForTest {
    task_id: String,
    reached: crossbeam_channel::Receiver<()>,
    release: Option<crossbeam_channel::Sender<()>>,
}

#[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
impl FinishedDeleteGateForTest {
    pub fn wait_until_parked(
        &self,
        timeout: Duration,
    ) -> Result<(), crossbeam_channel::RecvTimeoutError> {
        self.reached.recv_timeout(timeout)
    }

    pub fn release(&mut self) {
        if let Some(release) = self.release.take() {
            let _ = release.send(());
        }
    }
}

#[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
impl Drop for FinishedDeleteGateForTest {
    fn drop(&mut self) {
        self.release();
        if let Some(parks) = FINISHED_DELETE_PARKS.get() {
            parks.lock().unwrap().remove(&self.task_id);
        }
    }
}

#[cfg(any(debug_assertions, feature = "test-timing-hooks"))]
fn wait_on_finished_delete_gate_for_test(task_id: &str) {
    let park = FINISHED_DELETE_PARKS
        .get()
        .and_then(|parks| parks.lock().unwrap().remove(task_id));
    if let Some(park) = park {
        let _ = park.reached.send(());
        // Only the test's release channel can end this pause. An elapsed-time
        // auto-release would invalidate a concurrent status-operation proof.
        let _ = park.release.recv();
    }
}

fn is_zero_usize(value: &usize) -> bool {
    *value == 0
}

fn is_false(v: &bool) -> bool {
    !*v
}

/// Where a task's hard kill comes from, so replies can tell AFT's default
/// background limit apart from a `timeout` the caller passed.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HardKillSource {
    /// AFT's default background limit ([`DEFAULT_BG_TIMEOUT`]), possibly
    /// extended by a delegated worker's waits.
    Default,
    /// The caller's explicit `timeout`.
    Timeout,
    Scope,
    ScopedDefault,
}

/// A task's own kill deadline: it is killed once it has run `limit_ms`.
/// Distinct from how long any wait on it lasts.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
pub struct HardKillDeadline {
    pub limit_ms: u64,
    pub source: HardKillSource,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ExtendHardKillError {
    NotFound,
    NotRunning,
    Remote,
    TooLarge,
    SaveFailed,
}

/// A task killed by its hard kill, named by the limit that killed it.
pub(crate) fn hard_kill_reason(deadline: HardKillDeadline) -> String {
    let limit = crate::shell_format::format_wait_limit(deadline.limit_ms);
    let default_ms = DEFAULT_BG_TIMEOUT.as_millis() as u64;
    match deadline.source {
        HardKillSource::Default if deadline.limit_ms > default_ms => format!(
            "killed by AFT's default background limit, which waits on it had extended to {limit}, after the waits stopped (exit 124); the command itself did not fail"
        ),
        HardKillSource::Default => format!(
            "killed by AFT's default background limit of {limit} (exit 124); the command itself did not fail, pass a longer `timeout` if it needs more time"
        ),
        HardKillSource::Timeout => {
            format!("killed by the `timeout` of {limit} you passed (exit 124)")
        }
        // This path enforces task timeouts. Scope deadlines are report-only.
        HardKillSource::Scope | HardKillSource::ScopedDefault => {
            format!("killed by AFT's task time limit of {limit} (exit 124)")
        }
    }
}

impl HardKillDeadline {
    fn reported(metadata: &PersistedTask, renewable: bool) -> Option<Self> {
        let deadline = Self::from_metadata(metadata.timeout_ms, renewable);
        match metadata.task_scope_runtime_ms {
            Some(limit_ms) if deadline.is_none_or(|deadline| limit_ms <= deadline.limit_ms) => {
                Some(Self {
                    limit_ms,
                    source: HardKillSource::Scope,
                })
            }
            Some(_) => deadline.map(|mut deadline| {
                if deadline.source == HardKillSource::Default {
                    deadline.source = HardKillSource::ScopedDefault;
                }
                deadline
            }),
            // Old records have no saved scope runtime. Report only their task deadline.
            None => deadline,
        }
    }

    /// The deadline a task record carries. `renewable` is the record's
    /// `default_hard_kill`; for a record written before AFT stored it, a
    /// limit equal to the default is taken to be the default.
    fn from_metadata(timeout_ms: Option<u64>, renewable: bool) -> Option<Self> {
        let limit_ms = timeout_ms?;
        let source = if renewable || limit_ms == DEFAULT_BG_TIMEOUT.as_millis() as u64 {
            HardKillSource::Default
        } else {
            HardKillSource::Timeout
        };
        Some(Self { limit_ms, source })
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct RemoteRefusal {
    pub code: &'static str,
    pub message: String,
}

impl RemoteRefusal {
    /// `data` of a reply with this refusal, marked if the same call can work in
    /// a moment.
    pub fn reply_data(&self, mut data: serde_json::Value) -> serde_json::Value {
        if self.code == crate::process_spawn::NO_FILE_HANDLES_CODE {
            data["retryable"] = serde_json::Value::Bool(true);
        }
        data
    }

    /// Whether an error code names a `runon` task that never started.
    pub fn is_code(code: &str) -> bool {
        matches!(
            code,
            "remote_unavailable"
                | "runon_cd_outside_checkout"
                | "runon_edits_checkout"
                | crate::process_spawn::NO_FILE_HANDLES_CODE
        )
    }
}

#[derive(Clone)]
pub struct RunonLaunchState {
    pub accepted: bool,
    pub inputs_copied: bool,
    pub progress: remote::RemoteProgress,
    pub admission_note: Option<String>,
    pub terminal: Option<BgTaskSnapshot>,
}

#[derive(Clone)]
struct CachedRunonLaunchState {
    accepted: bool,
    inputs_copied: bool,
    progress: remote::RemoteProgress,
    admission_progress: Option<remote::RemoteAdmissionProgress>,
    not_started: bool,
    terminal: Option<BgTaskSnapshot>,
}

#[derive(Debug, Clone, Serialize)]
pub struct BgTaskSnapshot {
    #[serde(skip)]
    pub program_door_result_note: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub execution_mode: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sudo_refusal: Option<crate::local_secret::refusal::SudoRefusal>,
    #[serde(skip_serializing_if = "is_false")]
    pub app_launch_blocked: bool,
    #[serde(skip)]
    pub escape_advice: super::closed_login::EscapeAdvice,
    #[serde(skip)]
    pub missed_login: Option<super::closed_login::MissedLogin>,
    #[serde(skip)]
    pub saved_key_write_refused: bool,
    #[serde(skip)]
    pub secret_restart_notice_at: Option<u64>,
    #[serde(skip)]
    pub macos_exec_refusal: Option<super::sandbox_refusal::MacosExecRefusal>,
    #[serde(skip)]
    pub windows_msys_refusal: Option<super::sandbox_refusal::WindowsMsysRefusal>,
    #[serde(skip)]
    pub linux_namespace_refusal: Option<super::sandbox_refusal::LinuxNamespaceRefusal>,
    #[serde(skip)]
    pub settings_protection_notice: bool,
    #[serde(
        rename = "_bash_changed_files",
        skip_serializing_if = "Option::is_none"
    )]
    pub changed_files: Option<crate::protocol::Report>,
    #[serde(flatten)]
    pub info: BgTaskInfo,
    /// Command and launch description after task-aware masking. Neither is
    /// available for display if the snapshot cannot establish safe masking.
    #[serde(skip)]
    pub display_command: Option<String>,
    #[serde(skip)]
    pub description: Option<String>,
    #[serde(skip)]
    pub finished_at: Option<u64>,
    pub exit_code: Option<i64>,
    #[serde(skip)]
    pub timeout_cleanup: Option<super::process::TimeoutCleanup>,
    #[serde(skip)]
    pub timeout_waiting_on_local_approval: bool,
    #[serde(skip)]
    pub ssh_disconnect_after_question: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exit_marker_unavailable: Option<String>,
    pub child_pid: Option<u32>,
    pub workdir: String,
    pub output_preview: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bash_output_list_envelope: Option<ListEnvelope>,
    pub output_truncated: bool,
    /// True when output capture stopped before EOF or exceeded its drain deadline.
    #[serde(default, skip_serializing_if = "is_false")]
    pub output_incomplete: bool,
    pub output_path: Option<String>,
    pub stderr_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pty_rows: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pty_cols: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pty_screen: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scanner_report: Vec<PermissionAsk>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sandbox_native: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub sandbox_unavailable: bool,
    /// An explicit remote demand was refused before the command started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_refusal: Option<RemoteRefusal>,
    /// The build server's memory-kill cause and measurements, when reported.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_oom_kill: Option<remote::RemoteOomKill>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub remote_result_warning: Option<String>,
    /// Whether the runner confirmed input capture, retained through disk recovery.
    #[serde(skip)]
    pub remote_inputs_captured: Option<bool>,
    /// The build server said it has its copy of the files, which it can do
    /// before it accepts the job. False also means it hasn't said.
    #[serde(skip)]
    pub remote_inputs_copied: bool,
    /// The remote stream's phase: submitting, queued, waiting on a retained job,
    /// or running after execution evidence. Local and finished tasks omit it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<&'static str>,
    pub live_descendants: Option<Vec<LiveDescendant>>,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub live_descendants_omitted: usize,
    /// For a finished task, why `live_descendants` is null, or, with
    /// `listing_incomplete`, why the list may be only part of the group.
    /// Absent while the task runs and after a complete check.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_descendants_unavailable: Option<LiveDescendantsUnavailable>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub live_descendants_summary: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub kill_signaled: bool,
    #[serde(default, skip_serializing_if = "is_zero_usize")]
    pub kill_reached: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kill_state_warning: Option<String>,
    /// Result of probing cancellation of a finished task whose outcome is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_cancel: Option<String>,
    #[doc(hidden)]
    #[serde(skip)]
    pub stop_evidence: Option<SessionStopOutcome>,
    /// The task's own kill deadline, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hard_kill: Option<HardKillDeadline>,
    /// How long a still-running task has run so far (`duration_ms` is only
    /// set once it ends).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// The build server's job ID for a remote (`runon`) task, once the
    /// runner has supplied it in progress or acceptance.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_job_id: Option<String>,
    /// Where a live remote task is: capturing inputs, queued (and for how long),
    /// or running with the runner's stop deadline.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_phase_note: Option<String>,
    /// AFT has seen no sign that a live remote task's command started, so no
    /// text may say that it runs. False also when an old record can't tell.
    #[serde(default, skip_serializing_if = "is_false")]
    pub remote_not_started: bool,
}

impl BgTaskSnapshot {
    pub fn approval_ending_note(&self) -> Option<&'static str> {
        completion_preview::approval_ending_note(
            &self.info.status,
            self.timeout_waiting_on_local_approval,
            self.ssh_disconnect_after_question,
        )
    }
    /// The line for a stop, by a time limit or anything else, that could not
    /// be confirmed for every process of the command.
    pub fn timeout_cleanup_warning(&self) -> Option<&'static str> {
        timeout_cleanup_warning(&self.info.status, self.timeout_cleanup)
    }
}

fn timeout_cleanup_warning(
    status: &BgTaskStatus,
    cleanup: Option<super::process::TimeoutCleanup>,
) -> Option<&'static str> {
    if !cleanup.is_some_and(|cleanup| cleanup.is_unconfirmed()) {
        return None;
    }
    match status {
        BgTaskStatus::TimedOut => Some("The command timed out. AFT could not confirm that all child processes stopped; some may still be running."),
        // A kill ends as killed, or as failed when a memory or output limit
        // caused it. An unknown outcome already carries its own explanation.
        BgTaskStatus::Killed | BgTaskStatus::Failed => Some("AFT could not confirm that all child processes stopped; some may still be running."),
        _ => None,
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PatternMatchAckResult {
    pub watch_removed: bool,
    pub task_settled: bool,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct BgTaskHealthCounts {
    pub running: usize,
    pub pending_completions: usize,
    /// Abandoned undelivered results retired by this registry's disk sweeps.
    pub retired_undelivered_completions: u64,
    /// Scratch directories of finished commands still kept on disk.
    pub retained_scratch: RetainedScratchHealth,
    pub project_replay_failures: Vec<ProjectReplayFailureHealth>,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ProjectReplayFailureReason {
    SessionDirectoryPermissionDenied,
    SessionDirectoryOpenFailed,
    SessionDirectoryReadFailed,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ProjectReplayFailureHealth {
    pub session_dir: PathBuf,
    pub reason: ProjectReplayFailureReason,
    pub error: String,
    pub attempts: u32,
    pub retry_after_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TerminalOutputKind {
    Compressed,
    PlainBlob { shown_lines: usize },
    Raw,
    Structured,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TerminalOutputCache {
    output_preview: String,
    output_truncated: bool,
    compression_input_line_count: Option<usize>,
    kind: TerminalOutputKind,
    output_path: Option<String>,
    stderr_path: Option<String>,
    artifact_access: ArtifactRecoveryAccess,
    recovery: Option<RecoveryContext>,
    /// Computed once with the render, so status polls never rescan stderr.
    read_only_note: Option<String>,
    git_conflict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ArtifactRecoveryAccess {
    task_id: String,
    readable: bool,
    hint_names: BashHintNames,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecoveryContext {
    // Each capture has its own ending; concatenation cannot identify which
    // stream wrote last. These lines must survive both reply and reminder caps.
    final_lines: Vec<String>,
    dropped_by_class: BTreeMap<DropClass, usize>,
    had_inner_drop: bool,
    offset_hint_eligible: bool,
    offset_start_line: Option<usize>,
    byte_truncated: bool,
    disk_truncation: DiskTruncation,
    output_path: Option<String>,
    stderr_path: Option<String>,
    include_stderr_path: bool,
    artifact_access: ArtifactRecoveryAccess,
    /// The command exited non-zero, so the reply cap keeps failure lines
    /// from the middle of the output it cuts.
    failed_exit: bool,
}

fn optional_string_bytes(value: Option<&String>) -> u64 {
    value
        .map(|value| crate::memory::usize_to_u64(value.len()))
        .unwrap_or(0)
}

fn terminal_output_cache_estimated_bytes(cache: &TerminalOutputCache) -> u64 {
    let recovery_bytes = cache
        .recovery
        .as_ref()
        .map(|recovery| {
            crate::memory::usize_to_u64(recovery.dropped_by_class.len())
                .saturating_mul(
                    (std::mem::size_of::<DropClass>() + std::mem::size_of::<usize>()) as u64,
                )
                .saturating_add(optional_string_bytes(recovery.output_path.as_ref()))
                .saturating_add(optional_string_bytes(recovery.stderr_path.as_ref()))
                .saturating_add(recovery.final_lines.iter().fold(0_u64, |bytes, line| {
                    bytes.saturating_add(crate::memory::usize_to_u64(
                        std::mem::size_of::<String>() + line.len(),
                    ))
                }))
                .saturating_add(crate::memory::usize_to_u64(
                    recovery.artifact_access.task_id.len(),
                ))
        })
        .unwrap_or(0);
    (std::mem::size_of::<TerminalOutputCache>() as u64)
        .saturating_add(crate::memory::usize_to_u64(cache.output_preview.len()))
        .saturating_add(optional_string_bytes(cache.output_path.as_ref()))
        .saturating_add(optional_string_bytes(cache.stderr_path.as_ref()))
        .saturating_add(crate::memory::usize_to_u64(
            cache.artifact_access.task_id.len(),
        ))
        .saturating_add(recovery_bytes)
        .saturating_add(optional_string_bytes(cache.read_only_note.as_ref()))
}

fn completion_estimated_bytes(completion: &BgCompletion) -> u64 {
    (std::mem::size_of::<BgCompletion>() as u64)
        .saturating_add(crate::memory::usize_to_u64(completion.task_id.len()))
        .saturating_add(crate::memory::usize_to_u64(completion.session_id.len()))
        .saturating_add(crate::memory::usize_to_u64(completion.command.len()))
        .saturating_add(crate::memory::usize_to_u64(completion.output_preview.len()))
}

impl RecoveryContext {
    fn disk_truncated_prefix_bytes(&self) -> u64 {
        self.disk_truncation.total_prefix_bytes()
    }
    fn has_visible_drop(&self) -> bool {
        self.byte_truncated
            || self.disk_truncated_prefix_bytes() > 0
            || self.had_inner_drop
            || !self.dropped_by_class.is_empty()
    }
}

/// How much replay recovery a session task directory has seen.
///
/// `in_flight` answers "is a recovery running right now"; `finished` makes a
/// recovery that started and ended inside someone else's observation window
/// visible, which a flag alone cannot do. Comparing a snapshot against the
/// current value therefore answers "did any recovery of this session touch it
/// since I looked", which is what a destructive sweep needs to know.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SessionRecovery {
    in_flight: usize,
    finished: u64,
}

/// Marks a session's task directory as under replay recovery for as long as it
/// lives. Replay holds one per session it restores; the persisted GC skips a
/// session whose recovery is in flight and abandons any action on a session a
/// recovery touched while it was deciding.
#[doc(hidden)]
pub struct SessionRecoveryGuard {
    registry: BgTaskRegistry,
    key: Option<String>,
}

impl Drop for SessionRecoveryGuard {
    fn drop(&mut self) {
        let Some(key) = self.key.take() else {
            return;
        };
        let mut recoveries = self
            .registry
            .inner
            .session_recovery
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let Some(recovery) = recoveries.get_mut(&key) else {
            return;
        };
        recovery.in_flight = recovery.in_flight.saturating_sub(1);
        recovery.finished = recovery.finished.wrapping_add(1);
        // The entry outlives the recovery on purpose: a sweep that snapshotted
        // this session before the recovery started must still be able to see
        // that one ran, and a removed entry would read as "never touched".
    }
}

#[derive(Clone)]
pub struct BgTaskRegistry {
    pub(crate) inner: Arc<RegistryInner>,
}

/// Reserves one configure replay call, including at most one bounded disk scan.
/// Claim under lifecycle admission, then consume outside the lifecycle lock.
pub struct ProjectReplayBatch<'a> {
    registry: &'a BgTaskRegistry,
}

impl ProjectReplayBatch<'_> {
    pub fn replay_session_for_project(
        self,
        storage_dir: &Path,
        harness: &Harness,
        session_id: &str,
        project_root: &Path,
    ) -> Result<(), String> {
        self.replay_saved_session_for_project(
            storage_dir,
            &harness.storage_segment(),
            session_id,
            project_root,
        )
    }

    /// Saved task rows already name their storage namespace. MCP and federated
    /// namespace slugs cannot be converted back into their original harness.
    pub fn replay_saved_session_for_project(
        self,
        storage_dir: &Path,
        harness_segment: &str,
        session_id: &str,
        project_root: &Path,
    ) -> Result<(), String> {
        self.registry.replay_session_in_harness(
            storage_dir,
            session_id,
            Some(project_root),
            Some(harness_segment),
        )
    }

    pub fn continue_project_replay(
        self,
        storage_dir: &Path,
        harness: &Harness,
        session_id: &str,
        project_root: &Path,
        retry_due_failures: bool,
    ) -> Result<bool, String> {
        self.registry.continue_project_replay_in_harness(
            storage_dir,
            session_id,
            project_root,
            retry_due_failures,
            Some(&harness.storage_segment()),
        )
    }
}

impl Drop for ProjectReplayBatch<'_> {
    fn drop(&mut self) {
        self.registry
            .inner
            .project_replay_batch_claimed
            .store(false, Ordering::Release);
    }
}

#[derive(Debug, Serialize)]
pub struct ScopeKilledTask {
    pub task_id: String,
    pub session_id: String,
    pub remote: Option<ScopeRemoteCancel>,
    /// The task was in no live project registry: an earlier module instance
    /// saved it, and it was recovered from that saved record and stopped now
    /// rather than left running until its project binds again.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub from_saved_record: bool,
}

#[derive(Debug, Serialize)]
pub struct ScopeRemoteCancel {
    pub job_id: Option<String>,
    pub cancel: String,
}

#[derive(Default)]
pub struct ScopeKillReport {
    pub killed: Vec<ScopeKilledTask>,
    pub already_finished: usize,
}

mod cancelled_notices;
mod completion_listener;
pub use remote::stream_wait::CommandEnd;
mod promotion;
pub use completion_listener::BgCompletion;
#[path = "../poll_artifacts.rs"]
mod poll_artifacts;
pub use poll_artifacts::WaitCaptureStamp;
pub(super) mod launch_reply;
#[path = "../scratch_retention.rs"]
mod scratch_retention;
#[path = "../shell_registry.rs"]
mod shell_registry;
#[path = "../shell_viewers.rs"]
mod shell_viewers;
mod task_row_mirror;
#[cfg(test)]
mod task_row_mirror_tests;
#[path = "../terminal_persist.rs"]
mod terminal_persist;
use terminal_persist::SaveResult;
mod terminal_watch_ack;

pub use shell_registry::{ShellReader, ShellSnapshot, ShellSnapshotCache, SHELL_MASK_WITHHELD};
pub use shell_viewers::{ShellViewer, ShellViewers};
#[path = "../replay_liveness.rs"]
mod replay_liveness;
#[path = "../task_image_cleanup.rs"]
mod task_image_cleanup;

const MAX_DUPLICATE_COMMAND_TASKS_TO_CHECK: usize = 128;

pub struct DuplicateRunningTask {
    pub task_id: String,
    pub age: Duration,
    pub same_session: bool,
}

#[path = "../task_access.rs"]
mod task_access;
pub use scratch_retention::{RetainedScratchHealth, SCRATCH_RETENTION};
pub use task_access::safe_task_entry;

/// What woke the watchdog pass in which a task was observed terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WatchdogPassCause {
    /// A `wake_tx` send (reader or waiter signalled).
    Wake,
    /// The periodic ticker.
    Tick,
}

const PROJECT_REPLAY_SCAN_ENTRY_BUDGET: usize = 512;
/// Names from a session folder looked up in the database with one query.
const PROJECT_REPLAY_LOOKUP_GROUP: usize = 250;
const PROJECT_REPLAY_SCAN_TIME_BUDGET: Duration = Duration::from_millis(25);
const PROJECT_REPLAY_RETRY_INITIAL: Duration = Duration::from_millis(500);
const PROJECT_REPLAY_RETRY_MAX: Duration = Duration::from_secs(5);

struct ProjectReplayFailure {
    reason: ProjectReplayFailureReason,
    error: String,
    attempts: u32,
    retry_at: Instant,
}

struct ProjectReplaySessionScan {
    session_id: String,
    session_dir: PathBuf,
    entries: fs::ReadDir,
    entries_done: bool,
    seen_task_ids: HashSet<String>,
    /// Names listed so far whose rows were not looked up yet.
    unasked: Vec<String>,
    /// Names without a row, whose records still have to be read.
    unrecorded: VecDeque<String>,
    /// The task rows as the first lookup of this scan found them.
    rows: Option<replay_memo::RowStamp>,
    memo_stamp: Option<replay_memo::DirectoryStamp>,
}

struct ProjectReplayScanCursor {
    storage_dir: PathBuf,
    project_root: PathBuf,
    sessions: VecDeque<String>,
    known_sessions: HashSet<String>,
    current: Option<ProjectReplaySessionScan>,
    failures: HashMap<String, ProjectReplayFailure>,
    database_tasks: HashSet<(String, String)>,
    database_incomplete_reason: Option<&'static str>,
    database_replay_failed: bool,
    secret_database_deadline: Option<Instant>,
    #[cfg(any(test, feature = "test-support"))]
    total_examined: usize,
}

impl ProjectReplayScanCursor {
    fn new(storage_dir: &Path, project_root: &Path) -> Self {
        Self {
            storage_dir: storage_dir.to_path_buf(),
            project_root: canonicalized_path(project_root),
            sessions: VecDeque::new(),
            known_sessions: HashSet::new(),
            current: None,
            failures: HashMap::new(),
            database_tasks: HashSet::new(),
            database_incomplete_reason: None,
            database_replay_failed: false,
            secret_database_deadline: None,
            #[cfg(any(test, feature = "test-support"))]
            total_examined: 0,
        }
    }

    fn enqueue_sessions(&mut self, sessions: impl IntoIterator<Item = String>) {
        for session_id in sessions {
            if self.known_sessions.insert(session_id.clone()) {
                self.sessions.push_back(session_id);
            }
        }
    }

    fn invalidate_current_memo(&mut self) {
        self.current
            .as_mut()
            .expect("current project replay session")
            .memo_stamp = None;
    }

    fn park_session(
        &mut self,
        session_id: String,
        reason: ProjectReplayFailureReason,
        error: std::io::Error,
    ) {
        let failure = self.failures.entry(session_id.clone()).or_insert_with(|| {
            crate::slog_warn!(
                "failed to scan Bash task session {} during project replay; retry deferred: {error}",
                session_tasks_dir(&self.storage_dir, &session_id).display()
            );
            ProjectReplayFailure {
                reason,
                error: error.to_string(),
                attempts: 0,
                retry_at: Instant::now(),
            }
        });
        failure.attempts = failure.attempts.saturating_add(1);
        failure.reason = reason;
        failure.error = error.to_string();
        let backoff = PROJECT_REPLAY_RETRY_INITIAL
            .saturating_mul(1 << failure.attempts.saturating_sub(1).min(4))
            .min(PROJECT_REPLAY_RETRY_MAX);
        failure.retry_at = Instant::now() + backoff;
    }

    fn retry_at(&self) -> Option<Instant> {
        if self.current.is_some() || !self.sessions.is_empty() {
            return None;
        }
        self.failures.values().map(|failure| failure.retry_at).min()
    }

    fn retry_due_failures(&mut self) {
        let now = Instant::now();
        for (session_id, failure) in &self.failures {
            if failure.retry_at <= now {
                self.sessions.push_back(session_id.clone());
            }
        }
    }
}

struct ProjectReplayDiskBatch {
    tasks: Vec<PersistedTask>,
    examined: usize,
    incomplete_reason: Option<&'static str>,
    retry_deferred: bool,
    #[cfg(test)]
    bundle_reads: Vec<String>,
}

pub(crate) struct RegistryInner {
    local_secret_masks: Arc<crate::local_secret::scrub::Sessions>,
    local_secret_scrubbing: AtomicBool,
    secret_proxies: Mutex<HashMap<String, super::secrets::SharedRuntime>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    secret_recoveries: Mutex<HashMap<String, std::sync::Weak<Mutex<()>>>>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    deferred_sign_ins: Mutex<Option<HashMap<String, Instant>>>,
    /// Proxies that left `secret_proxies` and whose last lines aren't saved yet.
    stopping_secret_proxies: Mutex<HashMap<String, super::secrets::SharedRuntime>>,
    revoked_secret_authorizations: Mutex<HashSet<(String, String, u64)>>,
    memory_monitors: Mutex<HashMap<String, super::memory_limit::Monitor>>,
    task_scopes: super::task_scope::TaskScopes,
    #[cfg(unix)]
    pub(crate) db_hint_jobs:
        Mutex<HashMap<String, (std::sync::Weak<BgTask>, Arc<crate::bash_db_hints::HintJob>)>>,
    #[cfg(unix)]
    db_schema_hints: AtomicBool,
    background_admission: Mutex<()>,
    #[cfg(any(test, feature = "test-support"))]
    before_bootstrap_release: Mutex<
        Option<(
            std::sync::mpsc::Sender<String>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
    #[cfg(any(test, feature = "test-support"))]
    before_watchdog_registration: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<String>,
            std::sync::mpsc::Receiver<()>,
        )>,
    >,
    #[cfg(test)]
    before_promotion_commit:
        Mutex<Option<(std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>)>>,
    pub(crate) tasks: Mutex<task_records::TaskRecords>,
    drain_reply_slots:
        Mutex<HashMap<(String, String), std::sync::Weak<Mutex<BashDrainReplyState>>>>,
    /// Session owners of output files recovered from task records on disk.
    /// Identity snapshots prevent cached permissions from following a replaced
    /// I/O directory without keeping a descriptor open for each historical task.
    persisted_artifact_owners:
        Mutex<HashMap<PathBuf, (String, super::persistence::DirectorySnapshot)>>,
    task_read_records: Mutex<VecDeque<(PathBuf, Arc<task_access::TaskReadRecord>)>>,
    #[cfg(any(test, feature = "test-support"))]
    task_access_work: task_access::WorkCounters,
    /// Failed finished-task bundle deletions and their bounded retry count.
    finished_delete_attempts: Mutex<HashMap<String, usize>>,
    cleanup_queue: Mutex<VecDeque<String>>,
    persisted_gc_storage: Mutex<BTreeSet<PathBuf>>,
    retired_undelivered_completions: AtomicU64,
    /// Watchdog candidates only; terminal history stays in `tasks` for delivery.
    pub(crate) watchdog_tasks: CountedMutex<HashMap<String, Arc<BgTask>>>,
    folder_waits: folder_wait::FolderWaits,
    #[cfg(any(test, feature = "test-support"))]
    reclaim_kill_attempts: AtomicUsize,
    #[cfg(test)]
    process_group_sample_count: AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    completion_processing_attempts: AtomicUsize,
    #[cfg(any(test, feature = "test-support"))]
    reclaim_kill_noop: AtomicBool,
    /// Finished tasks whose scratch directory is kept on disk until its
    /// delete time, keyed by task id. See `scratch_retention`.
    retained_scratch: Mutex<HashMap<String, scratch_retention::RetainedScratch>>,
    revoked_scopes: Mutex<HashSet<(String, String, u64)>>,
    awaited_scope_ends: tokio::sync::watch::Sender<()>,
    /// While `Some`, restored unfinished remote tasks are not handed to a
    /// remote worker; their ids are collected here instead. Used by
    /// `recover_saved_scope_tasks`, whose caller must record the owner's
    /// pause before any restored command can reach the runner again, and
    /// then starts the workers with `start_held_remote_workers`.
    held_remote_workers: Mutex<Option<Vec<String>>>,
    /// Set on a registry built by `recover_saved_scope_tasks` only to stop a
    /// scope's saved tasks. It has no session to deliver to and is detached
    /// afterwards, so it never queues a completion or cancelled-call notice:
    /// those go to a project registry that registered the task, or are left
    /// in the task's record for its project's later replay.
    saved_task_recovery: AtomicBool,
    pub(crate) completions: Mutex<completion_queue::NoticeQueue<BgCompletion>>,
    awaited_work: parking_lot::Mutex<Option<std::sync::Weak<dyn awaited_work::Sink>>>,
    pub(crate) progress_sender: SharedProgressSender,
    watchdog_started: AtomicBool,
    pub(crate) shutdown: AtomicBool,
    detached: AtomicBool,
    remote_detached: tokio_util::sync::CancellationToken,
    pub(crate) long_running_reminder_enabled: AtomicBool,
    pub(crate) long_running_reminder_interval_ms: AtomicU64,
    /// The worker wait limit (`bash.worker_wait_max_ms`) last seen, in ms.
    /// A task reloaded after a restart is granted one such window from the
    /// restart; set at configure and by every renewal.
    worker_wait_window_ms: AtomicU64,
    persisted_gc_started: AtomicBool,
    #[cfg(test)]
    persisted_gc_runs: AtomicU64,
    /// aft.db recorded-process liveness queries issued, per-task or batched;
    /// tests count what persisted-GC sweeps cost.
    #[cfg(test)]
    gc_db_liveness_queries: AtomicU64,
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) child_polls: AtomicU64,
    /// Test-only count of task snapshots built (`snapshot_with_terminal_cache`,
    /// which can open task files on disk), by any caller. Tests use it to
    /// check that a held foreground bash call's periodic task checks build none.
    #[cfg(any(test, feature = "test-support"))]
    pub(crate) snapshots_built: AtomicU64,
    /// Name of the thread the per-storage-root persisted GC ran on. Lets the
    /// integration suite pin that the GC stays off the configure/replay thread
    /// (the replay caller is the standalone request loop).
    persisted_gc_thread: Mutex<Option<String>>,
    /// Replay-recovery activity per session task directory, keyed by the
    /// directory's name. Written by `SessionRecoveryGuard`, read by the
    /// persisted GC so a sweep never judges a session that replay is in the
    /// middle of restoring.
    session_recovery: Mutex<HashMap<String, SessionRecovery>>,
    /// Project replay retains its iterator between bounded maintenance passes
    /// rather than restarting at the first session after every bind.
    project_replay_scan: Mutex<Option<ProjectReplayScanCursor>>,
    project_replay_memo: Mutex<replay_memo::ReplayMemo>,
    #[cfg(test)]
    project_replay_examined: AtomicUsize,
    /// Task names that replay scans looked up in the database.
    #[cfg(test)]
    project_replay_names_asked: AtomicUsize,
    project_replay_batch_claimed: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    project_replay_scan_budget_for_test: Mutex<Option<(usize, Duration)>>,
    /// Output compression callback. Set by the context after construction.
    /// Takes (command, raw_output, exit_code) and returns compressed text. Called from
    /// the watchdog thread when a task reaches a terminal state and from
    /// `bash_status`/`list` snapshot reads. When `None`, output is returned
    /// uncompressed.
    pub(crate) compressor:
        Mutex<Option<Arc<dyn Fn(&str, String, Option<i64>) -> CompressionResult + Send + Sync>>>,
    pub(crate) db_pool: RwLock<Option<Arc<DbMutex>>>,
    personal_task_claims: RwLock<Option<Arc<legacy_adoption::Claims>>>,
    runner_completion_delivery_cutover: std::sync::OnceLock<u64>,
    speech_db_path: RwLock<Option<PathBuf>>,
    /// Ids of tasks whose aft.db row write found no handle attached. A
    /// configured root opens aft.db after its bind is acknowledged and
    /// releases the handle while it is unbound, so its tasks can be written
    /// to disk with no handle in place. Installing a handle writes each listed
    /// task's current row; without that, a task that finished in the gap would
    /// keep a missing or stale (still running) row.
    db_writes_awaiting_pool: Mutex<HashMap<String, super::store_writes::Ticket>>,
    deferred_watch_acks: terminal_watch_ack::DeferredWatchAcks,
    /// Whether the current interval without a handle has been logged, so the
    /// skipped writes are reported once per interval instead of once each.
    db_detached_logged: AtomicBool,
    /// Harness of the most recent configure of this root. Routes from several
    /// harnesses share the root, so this is only a fallback for a task,
    /// session or request that cannot name its own harness (a spawn with no
    /// route, metadata written before tasks recorded their harness).
    pub(crate) db_harness: RwLock<Option<String>>,
    /// Harness each session's tasks were started under, recorded when a task
    /// is registered. Row lookups for a session use it instead of
    /// `db_harness`, which only names the harness that configured the root
    /// most recently.
    session_harnesses: Mutex<HashMap<String, String>>,
    session_task_ids: Mutex<HashMap<String, HashSet<String>>>,
    /// Every harness that configured this root or started a task on it.
    /// Root-wide aft.db scans (pending wake keys, orphaned-watch retirement)
    /// cover all of them, because routes from several harnesses share the
    /// root. Bounded by the handful of harness kinds.
    seen_harnesses: Mutex<BTreeSet<String>>,
    pub(crate) compression_aggregates: Arc<CompressionAggregateCache>,
    pub(crate) wake_tx: crossbeam_channel::Sender<()>,
    pub(crate) wake_rx: crossbeam_channel::Receiver<()>,
    terminal_transition: tokio::sync::Notify,
    /// Which watchdog pass observed each task reach a terminal state: the
    /// wake channel or the periodic ticker. Tests assert the mechanism from
    /// this record instead of racing the 500 ms ticker on the wall clock.
    pub(crate) completion_pass_cause: Mutex<HashMap<String, WatchdogPassCause>>,
    pub(crate) watch_registry: CountedMutex<WatchRegistry>,
    persisted_watch_cursors: Mutex<HashMap<String, (u64, u64, u64)>>,
    live_delivery_sessions: Mutex<LiveDelivery>,
    retain_unrouted_completions: AtomicBool,
    completion_delivery_listener: Mutex<Option<completion_listener::Listener>>,
    /// The apps watching the shells list, once its service has read this
    /// registry (see `share_shell_viewers`).
    shell_viewers: RwLock<Option<Arc<ShellViewers>>>,
    live_delivery_lock_diagnostics: Arc<crate::lock_diagnostics::LockDiagnostics>,
    wait_detach: Mutex<WaitDetachState>,
    wait_registered_tasks: Mutex<HashMap<String, HashSet<String>>>,
    /// Per session, the tasks whose waiting call was cancelled and that the
    /// session has not been told about yet (`cancelled_call_unannounced`), so
    /// a bash-family reply finds them without locking every task.
    cancelled_call_tasks: Mutex<HashMap<String, HashSet<String>>>,
    bash_env_disclosed_sessions: Mutex<HashSet<String>>,
    bash_settings_disclosed_sessions: Mutex<HashSet<(String, String)>>,
}

#[derive(Default)]
struct WaitDetachState {
    active: HashMap<String, HashSet<String>>,
    detached: HashMap<String, HashSet<String>>,
    // Delivery hooks normally clear these. Expiry also bounds hosts that stop
    // emitting lifecycle events after a session is abandoned.
    pending: HashMap<String, Instant>,
}

const PENDING_WAIT_DETACH_TTL: Duration = Duration::from_secs(120);

/// A detach target shares this cache with the task's metadata writers. Its
/// mutex only protects published values: no disk or task-state work runs under it.
#[derive(Clone, Default)]
pub struct BashDrainReplyCache(Arc<Mutex<BashDrainReplyState>>);

#[derive(Clone, Default)]
pub struct BashDrainReplyState {
    pub completion_finished_at: Option<u64>,
    pub completion_delivered: bool,
    pub(crate) runner_completion_offers: usize,
    pub execution_note: Option<String>,
    pub deadline: Option<(HardKillDeadline, u64)>,
    pub mode: BgMode,
    pub inputs_captured: Option<bool>,
    pub inputs_copied: bool,
    /// A remote task's job ID and phase, so a reply formatted on the module
    /// loop can name the build-server job without reading task state.
    pub remote: Option<remote::RemoteProgress>,
    /// Artifact-free terminal diagnostics, published with the metadata before
    /// the full output renderer can finish the canonical snapshot below.
    pub uncaptured_terminal_facts: Option<Arc<BgTaskSnapshot>>,
    pub uncaptured_terminal: Option<Arc<BgTaskSnapshot>>,
}

impl BashDrainReplyCache {
    fn publish_metadata(&self, metadata: &PersistedTask, renewable: bool) {
        let note = rendered_execution_note(metadata);
        let deadline = HardKillDeadline::reported(metadata, renewable)
            .map(|deadline| (deadline, metadata.started_at));
        let inputs_captured = metadata
            .remote
            .as_ref()
            .filter(|remote| remote.explicit_runon)
            .map(|remote| remote.accepted);
        let terminal_facts =
            (inputs_captured == Some(false) && metadata.is_terminal()).then(|| {
                let mut snapshot = terminal_metadata_snapshot(metadata.clone());
                if let Some(note) = &note {
                    snapshot.output_preview = format!("{note}\n");
                }
                append_remote_report(&mut snapshot.output_preview, metadata);
                Arc::new(snapshot)
            });
        let mut published = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        published.execution_note = note;
        published.completion_finished_at = metadata.finished_at;
        published.completion_delivered = metadata.completion_delivered;
        // An off-thread write may publish an earlier offer while a later one
        // is already reserved in memory. Keep the send-attempt count monotonic.
        published.runner_completion_offers = published
            .runner_completion_offers
            .max(metadata.runner_completion_offers);
        published.deadline = deadline;
        published.mode = metadata.mode.clone();
        published.inputs_captured = inputs_captured;
        published.inputs_copied = metadata
            .remote
            .as_ref()
            .is_some_and(|remote| remote.inputs_copied());
        published.remote = metadata.remote.as_ref().map(remote::RemoteProgress::of);
        published.uncaptured_terminal_facts = terminal_facts;
        if inputs_captured != Some(false) || !metadata.is_terminal() {
            published.uncaptured_terminal = None;
        }
    }

    pub fn snapshot(&self) -> BashDrainReplyState {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

pub struct RouteCensusTask {
    pub harness: Option<String>,
    pub session_id: String,
    pub scope: Option<subc_protocol::scope::ScopeStamp>,
    pub running: bool,
    pub active_watches: usize,
    pub last_work_age_ms: u64,
}

#[path = "../task_types.rs"]
pub(crate) mod task_types;
#[doc(hidden)]
pub use task_types::BgTask;
use task_types::TerminalNotification;
pub(crate) use task_types::{BgTaskState, TaskRuntime};
pub struct ForegroundWaitGuard {
    registry: BgTaskRegistry,
    session_id: String,
    task_id: String,
    wait_mode: bool,
}

impl Drop for ForegroundWaitGuard {
    fn drop(&mut self) {
        if self.wait_mode {
            self.registry
                .end_wait_mode_session(&self.session_id, &self.task_id);
        } else {
            self.registry
                .unregister_foreground_task(&self.session_id, &self.task_id);
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecoveredDelivery {
    CallResult,
    Notice,
}

/// Sequencing for a task's aft.db mirror.
///
/// The JSON metadata is written while `BgTask::state` is held, so the file
/// always ends at the newest state. The matching aft.db upsert waits on the
/// process-wide aft.db mutex, which can be contended for seconds, so it runs
/// after `state` is released. Two such writes could then reach the database
/// out of order. Instead each capture (made under `state`, so in JSON write
/// order) takes a sequence number and replaces the task's single pending row,
/// and a flush writes whichever pending row is newest. A flush that finds the
/// row already written does nothing, so an older snapshot never replaces a
/// newer row.
///
/// Code that changes or deletes the task's row directly (an ack's
/// `completion_delivered` update, a GC or replay delete, an unlocked persist)
/// goes through [`with_task_db_fence`]: it writes any pending row first and
/// holds the flush lock while the direct change runs, so a queued snapshot
/// cannot land on top of it afterwards.
///
/// One instance is shared per (session id, task id) through a process-wide
/// map, so a registry that does not own the task (another project root's
/// actor receiving the ack) still finds it.
#[derive(Default)]
pub(crate) struct DbWriteOrder {
    /// Serializes recovered call settlement with the final runner notice send.
    /// A failed settlement chooses the notice lane instead of losing the result.
    recovered_delivery: Mutex<Option<RecoveredDelivery>>,
    recovered_reply_delivered: AtomicBool,
    /// Runner reminder sends that may still be staged, keyed by send ID.
    /// `None` until this process first loads the IDs the task record lists.
    runner_reminders: Mutex<Option<HashMap<String, Option<String>>>>,
    captured: AtomicU64,
    /// The newest captured row not yet written.
    ///
    /// Boxed because it holds a whole task record and is empty between writes.
    pending: Mutex<Option<Box<PendingDbWrite>>>,
    /// Sequence number of the last row written. Held for the whole write, so
    /// it also serializes the task's own aft.db writes and fences.
    written: Mutex<u64>,
    /// Counts this task's JSON metadata writes, and is held for each whole
    /// write. Writers that hold `state` take it after `state`. The remote
    /// output-progress checkpoint writes without holding `state`: it notes
    /// the count while it holds `state`, then writes only if the count has
    /// not moved since (see [`BgTaskRegistry::persist_task_checkpoint`]).
    json_writes: Mutex<u64>,
    /// Durability already completed for the current metadata bytes. Shared by
    /// all registries holding this task, including direct acknowledgement writes.
    pub(super) metadata_sync: Mutex<Option<super::persistence::MetadataSync>>,
    /// Kills of this task in flight in any registry of this process. After a
    /// restart two registries can hold the same saved command at once: a
    /// session stop recovers it into a private registry while startup
    /// recovery adopts it for its project. The command dies at the kill's
    /// signal, some time before that kill writes its exit marker, and the
    /// other holder must not take that gap for a command that vanished with
    /// an unknown outcome.
    kills_in_flight: Mutex<usize>,
    kills_settled: std::sync::Condvar,
    #[cfg(test)]
    before_fenced_change: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

/// A task's aft.db row captured under its state lock, written after it.
struct PendingDbWrite {
    seq: u64,
    registry: BgTaskRegistry,
    paths: TaskPaths,
    metadata: PersistedTask,
    ticket: Option<super::store_writes::Ticket>,
}

type DbWriteOrderKey = (String, String);

fn db_write_orders() -> &'static Mutex<HashMap<DbWriteOrderKey, std::sync::Weak<DbWriteOrder>>> {
    static ORDERS: std::sync::OnceLock<
        Mutex<HashMap<DbWriteOrderKey, std::sync::Weak<DbWriteOrder>>>,
    > = std::sync::OnceLock::new();
    ORDERS.get_or_init(|| Mutex::new(HashMap::new()))
}

impl DbWriteOrder {
    /// The shared write order for a task, created on first use. Entries whose
    /// tasks are all gone are swept as the map grows.
    pub(super) fn for_task(session_id: &str, task_id: &str) -> Arc<Self> {
        let mut orders = db_write_orders()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (session_id.to_string(), task_id.to_string());
        if let Some(order) = orders.get(&key).and_then(std::sync::Weak::upgrade) {
            return order;
        }
        if orders.len() >= 1024 && orders.len().is_power_of_two() {
            orders.retain(|_, order| order.strong_count() > 0);
        }
        let order = Arc::new(Self::default());
        orders.insert(key, Arc::downgrade(&order));
        order
    }

    pub(super) fn lookup(session_id: &str, task_id: &str) -> Option<Arc<Self>> {
        db_write_orders()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(session_id.to_string(), task_id.to_string()))
            .and_then(std::sync::Weak::upgrade)
    }

    /// Drops the map entry of a task no registry holds any more. A dead weak
    /// reference would otherwise keep the whole allocation until a later sweep.
    pub(super) fn forget_if_unused(session_id: &str, task_id: &str) {
        let mut orders = db_write_orders()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (session_id.to_string(), task_id.to_string());
        if orders
            .get(&key)
            .is_some_and(|order| order.strong_count() == 0)
        {
            orders.remove(&key);
        }
    }

    /// Whether a captured row still waits to be written.
    pub(super) fn has_pending_write(&self) -> bool {
        self.pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_some()
    }

    /// Records a kill of this task as in flight until [`Self::end_kill`].
    pub(super) fn begin_kill(&self) {
        *self
            .kills_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) += 1;
    }

    /// Ends a kill recorded by [`Self::begin_kill`], once it has written its
    /// outcome, and wakes readers waiting for it.
    pub(super) fn end_kill(&self) {
        let mut kills = self
            .kills_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *kills = kills.saturating_sub(1);
        if *kills == 0 {
            self.kills_settled.notify_all();
        }
    }

    /// Whether some registry in this process is killing this task.
    pub(super) fn kill_in_flight(&self) -> bool {
        *self
            .kills_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            > 0
    }

    /// Waits, at most `bound`, until no registry in this process is killing
    /// this task.
    pub(super) fn wait_for_kills(&self, bound: Duration) {
        let kills = self
            .kills_in_flight
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let _ = self
            .kills_settled
            .wait_timeout_while(kills, bound, |kills| *kills > 0);
    }

    /// Takes the JSON write lock; the guard holds the count of writes so far.
    fn lock_json_writes(&self) -> std::sync::MutexGuard<'_, u64> {
        self.json_writes
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Takes the flush lock and writes the pending row if it is newer than
    /// the last one written. The caller may keep the guard to run a direct
    /// row change before any later flush.
    fn flush_locked(&self) -> std::sync::MutexGuard<'_, u64> {
        let mut written = self
            .written
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(pending) = pending {
            if pending.seq > *written {
                pending.registry.dual_write_task_tracked(
                    &pending.paths,
                    &pending.metadata,
                    pending.ticket,
                );
                *written = pending.seq;
            } else if let Some(ticket) = pending.ticket {
                ticket.superseded();
            }
        }
        written
    }
}

/// Whether some registry in the process still holds this task (and so may
/// still write its aft.db row). Row pruning skips such tasks.
pub(crate) fn task_db_write_order_is_live(session_id: &str, task_id: &str) -> bool {
    DbWriteOrder::lookup(session_id, task_id).is_some()
}

/// Runs a direct change to a task's aft.db row (an update or delete that does
/// not go through a captured snapshot) so that no snapshot captured before it
/// lands after it: the pending snapshot, if any, is written first, and the
/// task's flush lock is held until `change` returns. Tasks no registry holds
/// have no pending snapshots, and `change` just runs.
///
/// `change` takes the aft.db mutex itself. Never call this while holding the
/// task's state lock or the aft.db mutex.
fn with_task_db_fence<R>(session_id: &str, task_id: &str, change: impl FnOnce() -> R) -> R {
    match DbWriteOrder::lookup(session_id, task_id) {
        Some(order) => {
            let _flush = order.flush_locked();
            #[cfg(test)]
            {
                let hook = order.before_fenced_change.lock().unwrap().take();
                if let Some(hook) = hook {
                    hook();
                }
            }
            change()
        }
        None => change(),
    }
}

/// Captures the aft.db row for metadata persisted while a task's state lock
/// is held, and flushes it when dropped.
///
/// Declare it before taking the lock: locals drop in reverse order, so the
/// lock guard is released first and the database write runs after it, on
/// every exit path including early `?` returns.
struct DeferredDbWrites<'a> {
    registry: &'a BgTaskRegistry,
    task: &'a BgTask,
    captured: bool,
}

impl<'a> DeferredDbWrites<'a> {
    fn new(registry: &'a BgTaskRegistry, task: &'a BgTask) -> Self {
        Self {
            registry,
            task,
            captured: false,
        }
    }

    /// Must be called right after the JSON write it mirrors, with that
    /// task's JSON write lock still held (and, for writers holding the task's
    /// state lock, that lock too), so the sequence number follows the JSON
    /// write order.
    fn capture(&mut self, metadata: &PersistedTask) {
        let order = &self.task.db_write_order;
        let seq = order.captured.fetch_add(1, Ordering::SeqCst) + 1;
        let mut pending = order
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pending.as_ref().is_none_or(|pending| pending.seq < seq) {
            let next = PendingDbWrite {
                seq,
                registry: self.registry.clone(),
                paths: self.task.paths.clone(),
                metadata: metadata.clone(),
                ticket: self.registry.task_row_ticket(&self.task.paths, metadata),
            };
            if let Some(old) = pending.replace(Box::new(next)) {
                if let Some(ticket) = old.ticket {
                    ticket.superseded();
                }
            }
        }
        self.captured = true;
    }
}

impl Drop for DeferredDbWrites<'_> {
    fn drop(&mut self) {
        if self.captured {
            drop(self.task.db_write_order.flush_locked());
        }
    }
}

pub use super::capture_cut::{ArtifactPage, ARTIFACT_PAGE_BYTES};

/// A caller's running task holding one of a project root's background slots,
/// as listed in a refusal of that caller's background launch.
pub(super) struct BackgroundSlotHolder {
    pub(super) task_id: String,
    pub(super) command: String,
    pub(super) age: Duration,
}

/// The background slots of a project root as one caller may see them.
struct SlotHolders {
    own: Vec<BackgroundSlotHolder>,
    /// Slots held by other sessions' tasks: only counted, never described.
    other_sessions: usize,
}

#[derive(Clone, Copy)]
enum CompletionTokenPolicy {
    Count,
    Skip,
}

struct CompletionTokenCounts {
    original_tokens: Option<u32>,
    compressed_tokens: Option<u32>,
    original_bytes: Option<i64>,
    compressed_bytes: Option<i64>,
    tokens_skipped: bool,
    intentionally_skipped: bool,
}

impl CompletionTokenCounts {
    fn skipped() -> Self {
        Self {
            original_tokens: None,
            compressed_tokens: None,
            original_bytes: None,
            compressed_bytes: None,
            tokens_skipped: true,
            intentionally_skipped: false,
        }
    }
}

impl Default for BgTaskRegistry {
    fn default() -> Self {
        Self::new(Arc::new(Mutex::new(None)))
    }
}

#[cfg(test)]
thread_local! {
    static TERMINAL_PERSIST_AFTER_DIRTY_CHECK: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = const { std::cell::RefCell::new(None) };
}

#[cfg(unix)]
const CLEANUP_RETRY_BACKOFF: Duration = Duration::from_secs(1);

#[cfg(unix)]
#[derive(Default)]
struct TaskScopeCleanupSlot {
    running: bool,
    done: bool,
    retry_at: Option<Instant>,
    pending_records: Option<HashMap<String, super::persistence::TaskRecordRef>>,
    #[cfg(test)]
    runs: usize,
}

#[cfg(unix)]
fn task_scope_cleanup_slots() -> &'static Mutex<HashMap<PathBuf, TaskScopeCleanupSlot>> {
    static SLOTS: std::sync::OnceLock<Mutex<HashMap<PathBuf, TaskScopeCleanupSlot>>> =
        std::sync::OnceLock::new();
    SLOTS.get_or_init(Default::default)
}

/// Where a registry sends a task's completion and cancelled-call notices.
enum NoticeTarget {
    /// This registry's own queue and index.
    Here,
    /// The project registry that shares the task.
    Elsewhere(BgTaskRegistry),
    /// Nowhere now: a `bash.kill_scope` recovery registry that shares the
    /// task with no project registry. The notice stays in the task's record.
    Nowhere,
}

/// The one in-memory task for an unfinished saved remote task, shared by
/// every registry in this process that restores it.
///
/// Two paths restore saved remote tasks: a project's replay when it binds,
/// and `recover_saved_scope_tasks` when the owner pauses a scope whose
/// project has not bound since the module restarted. Both can run at once.
/// If each built its own copy of a task, the copy the pause did not reach
/// would have its own worker, which reads its own uncancelled state and can
/// send the command to the runner after the owner stopped it. Instead the
/// first path to restore a task builds it and owns its worker, and the other
/// path registers the same task (see `restore_claimed_remote_task`).
struct SavedRemoteTaskClaim {
    task: std::sync::Weak<BgTask>,
    /// The owning registry holds the task without a worker until an owner's
    /// pause is recorded (see `hold_remote_worker`).
    held: bool,
    /// Registries that registered the task after it was built.
    adopters: Vec<std::sync::Weak<RegistryInner>>,
}

/// Claims by task id. An entry lives while some registry or worker still
/// holds its task; dead entries are dropped on the next restore.
///
/// Lock order. This mutex is always taken first, with no other lock held:
/// by `restore_claimed_remote_task` (from a project's replay, a watch's
/// single-task recovery, or `recover_saved_scope_tasks`) and by
/// `start_held_remote_workers`. While it is held, code registers or builds
/// a task, which takes registry-inner locks (`tasks`, `cleanup_queue`,
/// `watchdog_tasks`, `held_remote_workers`, and `cancelled_call_tasks` when
/// a saved cancelled-call flag is indexed), the task's `state`, and the
/// database pool and progress sender when a built task's saved watches are
/// re-armed; it sets the task's `notice_registry` and may spawn a remote
/// worker thread, which runs without this mutex. It never renders or
/// queues a completion: `publish_registered_task_notices` and every
/// `enqueue_completion_from_parts` (which nests a task's
/// `terminal_notification`, then its `state`, then the registry's
/// `completions`) run without it. Since no path takes this mutex while
/// holding another lock, it is outermost in every nesting and cannot be
/// part of a lock cycle. `notice_registry` is a leaf: no other lock is
/// taken while it is held.
fn saved_remote_task_claims() -> &'static Mutex<HashMap<String, SavedRemoteTaskClaim>> {
    static CLAIMS: std::sync::OnceLock<Mutex<HashMap<String, SavedRemoteTaskClaim>>> =
        std::sync::OnceLock::new();
    CLAIMS.get_or_init(|| Mutex::new(HashMap::new()))
}

pub(super) fn canonicalized_path(path: &Path) -> PathBuf {
    #[cfg(test)]
    ROOT_LOCK_PROBE.with(|hook| {
        if let Some(hook) = hook.borrow().as_ref() {
            hook();
        }
    });
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    #[cfg(test)]
    static ARTIFACT_RANGE_AFTER_STAT: std::cell::RefCell<Option<Box<dyn FnOnce(&TaskPaths)>>> = const { std::cell::RefCell::new(None) };
    static ARTIFACT_READ_ALL_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(test, feature = "test-support"))]
pub(crate) use test_support::ARTIFACT_PAGE_DELAY;

#[cfg(test)]
thread_local! { static ROOT_LOCK_PROBE: std::cell::RefCell<Option<Box<dyn Fn()>>> = const { std::cell::RefCell::new(None) }; }

#[cfg(any(test, feature = "test-support"))]
thread_local! {
    static TASK_STATE_LOCKS_FORBIDDEN: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) use test_support::forbid_task_state_locks_for_test;

#[cfg(all(test, unix))]
#[path = "../pty_lifecycle_tests.rs"]
mod pty_lifecycle_tests;

#[cfg(all(test, unix))]
#[path = "../watch_scan_tests.rs"]
mod watch_scan_tests;

#[cfg(any(test, feature = "test-support"))]
fn random_slug() -> String {
    // 8 bytes = 64-bit entropy → `bash-{16hex}`, matching the documented contract
    // at `generate_unique_task_id`. The width matters for duplicate checks on
    // completion delivery: a plugin can still hold a delivered task id waiting
    // for its acknowledgement after AFT has dropped it (a lost acknowledgement),
    // and AFT's uniqueness check cannot see that plugin-side set, so only entropy
    // keeps a new id from matching a stale one. With 32 bits a long session could
    // reuse an id, and the plugin would then skip the new task's delivery.
    let mut bytes = [0u8; 8];
    // getrandom is a transitive dependency; use it directly for OS entropy.
    getrandom::fill(&mut bytes).unwrap_or_else(|_| {
        // Extremely unlikely fallback: time + pid mix across all 8 bytes.
        let t = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        let p = u64::from(std::process::id());
        bytes.copy_from_slice(&(t ^ p.rotate_left(32)).to_le_bytes());
    });
    // `bash-` + 16 lowercase hex chars — compact, OS-entropy backed.
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("bash-{hex}")
}

#[cfg(test)]
#[path = "../pty_completion_test.rs"]
mod pty_completion_tests;

#[cfg(test)]
#[path = "../completion_redaction_tests.rs"]
mod completion_redaction_tests;

#[path = "../completion_preview.rs"]
mod completion_preview;

#[path = "../watch_scan.rs"]
mod watch_scan;

#[path = "../verified_kill.rs"]
mod verified_kill;
#[cfg(windows)]
pub(super) use launch::UncommittedLayout as ProviderTaskCleanup;
#[cfg(windows)]
pub(crate) use verified_kill::mxc_stop_confirmed;
#[cfg(all(test, windows))]
#[path = "../windows_job_tests.rs"]
mod windows_job_tests;
#[cfg(windows)]
#[path = "../windows_kill.rs"]
mod windows_kill;
#[cfg(any(test, feature = "test-support"))]
pub(crate) use verified_kill::install_kill_signal_gate_for_test;
pub(super) use verified_kill::log_bash_kill;
pub use verified_kill::stop_tasks_in_parallel;
#[cfg(any(test, feature = "test-support"))]
use verified_kill::wait_on_kill_signal_gate_for_test;
use verified_kill::{
    close_pty_master, finished_group_is_still_the_tasks, record_group_check,
    settle_killed_process_group,
};

mod persisted_exit_recovery;

#[path = "../pty_input_write.rs"]
mod pty_input_write;

#[path = "../adopted_identity.rs"]
mod adopted_identity;
mod kill_state;
mod pty_capture;
use kill_state::{
    forced_terminal_exit_code, kill_marker_failure_reason, kill_outcome_reason,
    terminal_exit_code_for_status, KillSignalPlan, KillStateSave,
};

#[path = "../awaited_work.rs"]
#[doc(hidden)]
pub mod awaited_work;
#[path = "../completion_queue.rs"]
pub(crate) mod completion_queue;
#[doc(hidden)]
pub use completion_queue::MAX_QUEUED_PER_SESSION as MAX_COMPLETION_NOTICES_PER_SESSION;

use completion_preview::{append_remote_report, rendered_execution_note};

#[path = "../raw_render.rs"]
mod raw_render;
use raw_render::{render_raw_passthrough, render_structured_output};
#[path = "../read_only_status.rs"]
mod read_only_status;
use read_only_status::{push_read_only_note, source_read_only_note_for};

#[cfg(all(test, unix))]
#[path = "../give_way_tests.rs"]
mod give_way_tests;
#[cfg(all(test, unix))]
#[path = "../spawn_tests.rs"]
mod spawn_tests;

#[cfg(all(test, target_os = "linux"))]
#[path = "../scope_start_tests.rs"]
mod scope_start_tests;
#[cfg(all(test, target_os = "linux"))]
#[path = "../task_scope_tests.rs"]
mod task_scope_tests;

#[cfg(all(test, unix))]
#[path = "../completion_replay_ordering_tests.rs"]
mod completion_replay_ordering_tests;
#[cfg(any(test, feature = "test-support"))]
#[path = "../registry_test_support.rs"]
#[doc(hidden)]
pub mod test_support;

#[cfg(all(test, target_os = "macos"))]
#[path = "../escaped_stop_tests.rs"]
mod escaped_stop_tests;
#[cfg(all(test, unix))]
#[path = "../kill_survivor_tests.rs"]
mod kill_survivor_tests;

#[cfg(all(test, unix))]
#[path = "../output_limit_tests.rs"]
mod output_limit_tests;

#[cfg(test)]
#[path = "../memory_limit_tests.rs"]
mod memory_limit_tests;

#[cfg(test)]
#[path = "../watchdog_cost_test.rs"]
mod watchdog_cost_tests;

impl BgTaskRegistry {
    #[cfg(unix)]
    pub(crate) fn bind_provider_preflight(
        &self,
        task_id: &str,
        layout: Option<Arc<crate::shell_env_provider::PreflightLayout>>,
    ) {
        let Some(task) = self.task(task_id) else {
            return;
        };
        let Ok(state) = task.lock_state() else {
            return;
        };
        if !state.metadata.status.is_terminal() {
            *task
                .provider_preflight
                .lock()
                .unwrap_or_else(|e| e.into_inner()) = layout;
        }
    }
    pub(crate) fn bind_start_view(
        &self,
        task_id: &str,
        view: Option<crate::gh_shim_speech::start_view::StartView>,
    ) {
        let Some(task) = self.task(task_id) else {
            return;
        };
        let Ok(state) = task.lock_state() else { return };
        // A fast command can finish before spawn returns its id. Holding the
        // state lock makes transfer atomic with respect to terminalization.
        if !state.metadata.status.is_terminal() {
            *task
                .start_view
                .lock()
                .unwrap_or_else(|error| error.into_inner()) = view;
        }
    }

    pub fn changed_files_budget(
        &self,
        task_id: &str,
        deadline: Option<Instant>,
    ) -> Option<crate::bash_changed_files::BudgetGuard> {
        Some(self.task(task_id)?.changed_files.as_ref()?.budget(deadline))
    }
    fn changed_files_report(&self, task_id: &str) -> Option<crate::protocol::Report> {
        let task = self.task(task_id)?;
        let mut report = task.changed_files.as_ref()?.finish().clone();
        self.mask_completion_text(task_id, &mut report.text);
        for file in &mut report.files {
            if let Some(diff) = &mut file.diff {
                self.mask_completion_text(task_id, diff);
            }
        }
        Some(report)
    }
    /// The watchdog pass cause recorded when `task_id` was first observed
    /// terminal, if the watchdog (rather than a status poll) observed it.
    pub fn completion_pass_cause(&self, task_id: &str) -> Option<WatchdogPassCause> {
        self.inner
            .completion_pass_cause
            .lock()
            .ok()
            .and_then(|map| map.get(task_id).copied())
    }

    pub fn new(progress_sender: SharedProgressSender) -> Self {
        super::process::remember_own_filter_count();
        Self::with_local_secret_masks(progress_sender, Arc::default())
    }

    pub fn with_local_secret_masks(
        progress_sender: SharedProgressSender,
        masks: Arc<crate::local_secret::scrub::Sessions>,
    ) -> Self {
        #[cfg(unix)]
        crate::posix_spawn::initialize();
        let (wake_tx, wake_rx) = crossbeam_channel::bounded(1);
        let registry = Self {
            inner: Arc::new(RegistryInner {
                local_secret_masks: masks,
                local_secret_scrubbing: AtomicBool::new(false),
                memory_monitors: Mutex::new(HashMap::new()),
                task_scopes: super::task_scope::TaskScopes::default(),
                secret_proxies: Mutex::new(HashMap::new()),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                secret_recoveries: Mutex::new(HashMap::new()),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                deferred_sign_ins: Mutex::new(None),
                stopping_secret_proxies: Mutex::new(HashMap::new()),
                revoked_secret_authorizations: Mutex::new(HashSet::new()),
                #[cfg(unix)]
                db_hint_jobs: Mutex::new(HashMap::new()),
                #[cfg(unix)]
                db_schema_hints: AtomicBool::new(true),
                background_admission: Mutex::new(()),
                #[cfg(any(test, feature = "test-support"))]
                before_bootstrap_release: Mutex::new(None),
                #[cfg(any(test, feature = "test-support"))]
                before_watchdog_registration: Mutex::new(None),
                #[cfg(test)]
                before_promotion_commit: Mutex::new(None),
                tasks: Mutex::default(),
                drain_reply_slots: Mutex::new(HashMap::new()),
                persisted_artifact_owners: Mutex::new(HashMap::new()),
                task_read_records: Mutex::new(VecDeque::new()),
                #[cfg(any(test, feature = "test-support"))]
                task_access_work: task_access::WorkCounters::default(),
                finished_delete_attempts: Mutex::new(HashMap::new()),
                cleanup_queue: Mutex::new(VecDeque::new()),
                persisted_gc_storage: Mutex::new(BTreeSet::new()),
                retired_undelivered_completions: AtomicU64::new(0),
                watchdog_tasks: CountedMutex::new(HashMap::new()),
                folder_waits: Default::default(),
                #[cfg(any(test, feature = "test-support"))]
                reclaim_kill_attempts: AtomicUsize::new(0),
                #[cfg(test)]
                process_group_sample_count: AtomicUsize::new(0),
                #[cfg(any(test, feature = "test-support"))]
                completion_processing_attempts: AtomicUsize::new(0),
                #[cfg(any(test, feature = "test-support"))]
                reclaim_kill_noop: AtomicBool::new(false),
                retained_scratch: Mutex::new(HashMap::new()),
                revoked_scopes: Mutex::new(HashSet::new()),
                awaited_scope_ends: tokio::sync::watch::Sender::new(()),
                held_remote_workers: Mutex::new(None),
                saved_task_recovery: AtomicBool::new(false),
                completions: Mutex::new(Default::default()),
                awaited_work: Default::default(),
                progress_sender,
                watchdog_started: AtomicBool::new(false),
                shutdown: AtomicBool::new(false),
                detached: AtomicBool::new(false),
                remote_detached: tokio_util::sync::CancellationToken::new(),
                long_running_reminder_enabled: AtomicBool::new(true),
                long_running_reminder_interval_ms: AtomicU64::new(600_000),
                worker_wait_window_ms: AtomicU64::new(
                    crate::config::DEFAULT_BASH_WORKER_WAIT_MAX_MS,
                ),
                persisted_gc_started: AtomicBool::new(false),
                #[cfg(test)]
                persisted_gc_runs: AtomicU64::new(0),
                #[cfg(test)]
                gc_db_liveness_queries: AtomicU64::new(0),
                #[cfg(any(test, feature = "test-support"))]
                child_polls: AtomicU64::new(0),
                #[cfg(any(test, feature = "test-support"))]
                snapshots_built: AtomicU64::new(0),
                persisted_gc_thread: Mutex::new(None),
                session_recovery: Mutex::new(HashMap::new()),
                project_replay_scan: Mutex::new(None),
                project_replay_memo: Mutex::new(Default::default()),
                #[cfg(test)]
                project_replay_examined: AtomicUsize::new(0),
                #[cfg(test)]
                project_replay_names_asked: AtomicUsize::new(0),
                project_replay_batch_claimed: AtomicBool::new(false),
                #[cfg(any(test, feature = "test-support"))]
                project_replay_scan_budget_for_test: Mutex::new(None),
                compressor: Mutex::new(None),
                db_pool: RwLock::new(None),
                personal_task_claims: RwLock::new(None),
                runner_completion_delivery_cutover: std::sync::OnceLock::new(),
                speech_db_path: RwLock::new(None),
                db_writes_awaiting_pool: Mutex::new(HashMap::new()),
                deferred_watch_acks: Default::default(),
                db_detached_logged: AtomicBool::new(false),
                db_harness: RwLock::new(None),
                session_harnesses: Mutex::new(HashMap::new()),
                session_task_ids: Mutex::new(HashMap::new()),
                seen_harnesses: Mutex::new(BTreeSet::new()),
                compression_aggregates: Arc::new(CompressionAggregateCache::default()),
                wake_tx,
                wake_rx,
                terminal_transition: tokio::sync::Notify::new(),
                completion_pass_cause: Mutex::new(HashMap::new()),
                watch_registry: CountedMutex::new(WatchRegistry::default()),
                persisted_watch_cursors: Mutex::new(HashMap::new()),
                live_delivery_sessions: Mutex::new(LiveDelivery::default()),
                retain_unrouted_completions: AtomicBool::new(false),
                completion_delivery_listener: Mutex::default(),
                shell_viewers: RwLock::default(),
                live_delivery_lock_diagnostics: crate::lock_diagnostics::LockDiagnostics::new(
                    file!(),
                ),
                wait_detach: Mutex::new(WaitDetachState::default()),
                wait_registered_tasks: Mutex::new(HashMap::new()),
                cancelled_call_tasks: Mutex::new(HashMap::new()),
                bash_env_disclosed_sessions: Mutex::new(HashSet::new()),
                bash_settings_disclosed_sessions: Mutex::new(HashSet::new()),
            }),
        };
        census::track(&registry.inner);
        registry
    }

    pub fn set_harness(&self, harness: Harness) {
        let segment = harness.storage_segment();
        if let Ok(mut seen) = self.inner.seen_harnesses.lock() {
            seen.insert(segment.clone());
        }
        if let Ok(mut slot) = self.inner.db_harness.write() {
            *slot = Some(segment);
        }
    }

    pub fn claim_bash_env_disclosure(&self, session_id: &str) -> bool {
        self.inner
            .bash_env_disclosed_sessions
            .lock()
            .is_ok_and(|mut sessions| sessions.insert(session_id.to_string()))
    }

    pub fn claim_bash_settings_notice(&self, session: &str, notice: &str) -> bool {
        self.inner
            .bash_settings_disclosed_sessions
            .lock()
            .is_ok_and(|mut sessions| sessions.insert((session.to_string(), notice.to_string())))
    }

    #[doc(hidden)]
    pub fn compression_aggregate_cache(&self) -> Arc<CompressionAggregateCache> {
        Arc::clone(&self.inner.compression_aggregates)
    }

    pub fn configure_long_running_reminders(&self, enabled: bool, interval_ms: u64) {
        self.inner
            .long_running_reminder_enabled
            .store(enabled, Ordering::SeqCst);
        self.inner
            .long_running_reminder_interval_ms
            .store(interval_ms, Ordering::SeqCst);
    }

    pub fn detach(&self) {
        // The registry accepts no more task writes once it is detached.
        self.save_all_live_secret_lines();
        self.inner.detached.store(true, Ordering::SeqCst);
        self.inner.shutdown.store(true, Ordering::SeqCst);
        {
            let proxies = std::mem::take(
                &mut *self
                    .inner
                    .secret_proxies
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()),
            );
            for runtime in proxies.into_values() {
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                runtime
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .detach_for_restart();
                #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                runtime.lock().unwrap_or_else(|p| p.into_inner()).stop();
            }
        }
        if let Ok(mut tasks) = self.inner.tasks.lock() {
            for task in tasks.values() {
                if let Ok(mut state) = task.lock_state() {
                    #[cfg(unix)]
                    if state.metadata.detached_output
                        && matches!(&state.runtime, TaskRuntime::Piped(Some(_)))
                    {
                        self.inner.local_secret_masks.checkpoint_restart_preview(
                            &task.session_id,
                            &task.paths.session_dir,
                            &task.task_id,
                            || {
                                super::detached_output::checkpoint_preview(
                                    &state.metadata,
                                    &task.paths,
                                )
                            },
                        );
                    }
                    match &mut state.runtime {
                        TaskRuntime::Piped(child) => *child = None,
                        TaskRuntime::Pty(runtime) => *runtime = None,
                    }
                    state.detached = true;
                }
            }
            tasks.clear();
        }
        #[cfg(unix)]
        self.inner.local_secret_masks.forget_detached_readers();
        self.inner
            .project_replay_scan
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        *self
            .inner
            .project_replay_memo
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Default::default();
        self.prune_session_harnesses();
        self.inner.remote_detached.cancel();
    }

    pub fn shutdown(&self) {
        let tasks = self
            .inner
            .tasks
            .lock()
            .map(|tasks| {
                tasks
                    .values()
                    .map(|task| (task.task_id.clone(), task.session_id.clone()))
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        stop_tasks_in_parallel(tasks, |(task_id, session_id)| {
            let _ = self.kill(&task_id, &session_id);
        });
    }

    pub(crate) fn retain_tool_output_store(&self, harness: &Path) {
        self.inner
            .persisted_gc_storage
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(harness.to_path_buf());
        self.start_watchdog();
    }

    fn start_watchdog(&self) {
        if !self.inner.watchdog_started.swap(true, Ordering::SeqCst) {
            super::watchdog::start(self.clone());
        }
    }
}

#[cfg(all(test, unix))]
#[path = "registry_cleanup_timing_tests.rs"]
mod cleanup_phase_timing;

#[cfg(test)]
#[path = "registry_terminal_cache_tests.rs"]
mod a02_tests;

#[cfg(all(test, unix))]
mod adopted_kill_race_tests;

#[cfg(all(test, any(target_os = "macos", target_os = "linux")))]
mod app_launch_notice_tests;

#[cfg(test)]
mod closed_login_notice_tests;

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs;
    use std::io::Write;
    use std::sync::atomic::{AtomicBool, AtomicUsize};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime};

    use super::test_support::{
        append_each_line_output, each_line_running_fixture, each_line_running_fixture_with_once,
        lifecycle_running_fixture, KillTasksOnDrop,
    };
    use super::*;

    use crate::bash_background::output::FINAL_OUTPUT_CAP_BYTES;
    use crate::bash_background::persistence::{
        create_task_layout, read_task, task_paths, write_task, write_task_at,
    };

    // Keep the existing test selectors and share their fixtures across areas.
    include!("registry_completion_tests.rs");
    include!("registry_terminal_save_tests.rs");
    include!("registry_cleanup_tests.rs");
    include!("registry_launch_tests.rs");
    include!("registry_index_tests.rs");
    include!("registry_output_tests.rs");
    include!("registry_lifecycle_tests.rs");
    include!("registry_recovery_tests.rs");
    include!("registry_watch_tests.rs");
    include!("registry_local_secret_tests.rs");
    include!("shortened_output_tests.rs");
}

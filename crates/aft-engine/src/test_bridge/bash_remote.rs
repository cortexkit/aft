//! Fixtures for daemon tests that exercise shell execution and remote jobs.

use crate::bash_background::{self as background, frames, persistence, registry};
use crate::sandbox_spawn as sandbox_engine;
use std::path::{Path, PathBuf};

pub mod completion_queue {
    pub const MAX_QUEUED_PER_SESSION: usize =
        crate::bash_background::registry::completion_queue::MAX_QUEUED_PER_SESSION;
}

#[cfg(unix)]
pub use crate::pinned_dir::with_openat_file_hook;
pub use crate::pinned_dir::work_counts;

#[cfg(unix)]
pub fn watch_pty_write_start_for_test(task_id: &str) -> crossbeam_channel::Receiver<()> {
    background::pty_process::watch_pty_write_start_for_test(task_id)
}

#[cfg(unix)]
pub fn take_stderr_scans(path: &Path) -> (usize, u64) {
    background::buffer::take_stderr_scans(path)
}

#[cfg(unix)]
pub fn scoped_listing_failure(pgid: i32) -> impl Drop {
    background::process::group_listing_test::scoped_listing_failure(pgid)
}

pub fn canonical_root_path(path: &Path) -> std::io::Result<PathBuf> {
    persistence::canonical_root_path(path)
}

pub fn is_system_temp_path(path: &Path) -> bool {
    crate::bash_permissions::is_system_temp_path(path)
}

#[cfg(unix)]
pub fn resolve_posix_shell() -> PathBuf {
    registry::resolve_posix_shell()
}

pub fn successful_spawn_response(
    request_id: &str,
    session_id: &str,
    task_id: &str,
    pty: bool,
    ctx: &crate::context::AppContext,
) -> crate::protocol::Response {
    background::successful_spawn_response(request_id, session_id, task_id, pty, ctx)
}

pub fn bash_bodies(
    metadata: &persistence::PersistedTask,
    output_bytes: Option<u64>,
    streams: Option<(String, String)>,
) -> frames::BashBodies {
    frames::bash_bodies(metadata, output_bytes, streams)
}

pub fn recovered_bash_frame(
    snapshot: registry::BgTaskSnapshot,
    key: &crate::db::call_ledger::Key,
    root: &Path,
    scope: Option<crate::output_store::OutputScope>,
) -> Option<frames::RecoveredFrame> {
    frames::recovered_bash_frame(snapshot, key, root, scope)
}

pub fn record_service(root: &Path) -> std::sync::Arc<crate::gh_shim_speech::service::Service> {
    crate::gh_shim_speech::service::record_service(root)
}

pub mod registry_support {
    pub use crate::bash_background::registry::test_support::*;
}
pub use crate::bash_background::registry::return_files::return_types::{
    ReturnOutcome, ReturnedPath,
};
pub use crate::bash_parse::LITERAL_APPEND_CASES;
pub use crate::windows_shell::testable_types::{CandidateFailure, PipedAttemptError, WindowsShell};

pub fn spawn_piped_candidates<C>(
    candidates: &[WindowsShell],
    spawn: impl FnMut(&WindowsShell, bool) -> Result<C, PipedAttemptError>,
) -> Result<(C, usize, bool), CandidateFailure<PipedAttemptError>> {
    crate::windows_shell::spawn_piped_candidates(candidates, spawn)
}

pub fn windows_shell_args<'a>(shell: &'a WindowsShell, command: &'a str) -> Vec<&'a str> {
    shell.args(command)
}

pub fn windows_shell_binary(shell: &WindowsShell) -> std::borrow::Cow<'_, str> {
    shell.binary()
}

pub fn running(metadata: &persistence::PersistedTask) -> background::scoped_tasks::Running {
    background::scoped_tasks::running(metadata)
}

pub fn should_suppress_grep_footer(path: Option<&str>, project_root: &Path) -> bool {
    crate::bash_rewrite::rules::should_suppress_grep_footer(path, project_root)
}

pub fn grep_basic_regex_has_dialect_conflict(pattern: &str) -> bool {
    crate::bash_rewrite::rules::grep_basic_regex_has_dialect_conflict(pattern)
}

pub fn find_request(command: &str) -> Option<serde_json::Value> {
    crate::bash_rewrite::rules::find_request(command)
}

pub fn grep_request(command: &str, binary: &str) -> Option<serde_json::Value> {
    crate::bash_rewrite::rules::grep_request(command, binary)
}

pub fn with_artifact_opens<T>(run: impl FnOnce(&std::cell::Cell<u64>) -> T) -> T {
    background::buffer::ARTIFACT_OPENS.with(run)
}

impl BgTask {
    pub fn task_id(&self) -> &str {
        &self.task_id
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn paths(&self) -> &persistence::TaskPaths {
        &self.paths
    }

    pub fn test_lock_state(&self) -> std::sync::LockResult<std::sync::MutexGuard<'_, BgTaskState>> {
        self.lock_state()
    }
}

impl BgTaskState {
    pub fn metadata(&self) -> &persistence::PersistedTask {
        &self.metadata
    }

    pub fn metadata_mut(&mut self) -> &mut persistence::PersistedTask {
        &mut self.metadata
    }

    pub fn buffer(&self) -> &BgBuffer {
        &self.buffer
    }

    pub fn buffer_mut(&mut self) -> &mut BgBuffer {
        &mut self.buffer
    }

    pub fn runtime_mut(&mut self) -> &mut TaskRuntime {
        &mut self.runtime
    }
}

pub fn poll_task(
    registry: &registry::BgTaskRegistry,
    task: &std::sync::Arc<BgTask>,
) -> Result<(), String> {
    registry.poll_task(task)
}

pub mod remote_wire {
    pub use crate::exec_remote::wire_fixture::*;
}

#[cfg(unix)]
pub use registry::runon_capture::set_test_cap;

pub fn child_polls(registry: &registry::BgTaskRegistry) -> u64 {
    registry
        .inner
        .child_polls
        .load(std::sync::atomic::Ordering::Relaxed)
}

pub fn snapshots_built(registry: &registry::BgTaskRegistry) -> u64 {
    registry
        .inner
        .snapshots_built
        .load(std::sync::atomic::Ordering::Relaxed)
}

#[cfg(unix)]
pub mod remote_support {
    pub use crate::shell_test_fixtures::remote::*;
}

mod speech;
pub use speech::*;

mod fixture_paths;
pub use fixture_paths::{bash_background, bash_rewrite};
use std::path::Path;

pub use aft_shell::test_bridge::*;

#[cfg(unix)]
mod busy_root_ext;
#[cfg(unix)]
pub use busy_root_ext::*;

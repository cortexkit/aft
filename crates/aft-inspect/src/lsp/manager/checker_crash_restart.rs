//! Restart a Pyright-family server whose checker crashed on a file.
//!
//! When Pyright's checker throws while checking a file, `SourceFile.check`
//! stores one "An internal error occurred while type checking file"
//! diagnostic (see `has_pyright_checker_failure`) and marks the file as
//! checked. The same server then answers every later pull for the file with
//! that record until the file's text changes or the server restarts, so
//! asking it again cannot help.
//!
//! Pyright up to 1.1.414 gets into that state after AFT closes a file that is
//! outside Pyright's tracked files and opens it again (a scoped inspect opens
//! and closes the files it checks; an edit opens the file again). The close
//! removes the file from Pyright's program but keeps type-evaluator caches
//! that still point into the removed parse tree, and checking the reopened
//! file reads analysis data that no longer exists. Pyright fixed this upstream
//! in commit d4b91d37b2 (it recreates the evaluator when it removes files),
//! which no release up to 1.1.414 contains. Once the managed Pyright includes
//! that fix, this restart can be revisited.
//!
//! A new server process has no stale caches, so a scoped inspect that gets the
//! crash record restarts the server once and asks the new one. Restarts are
//! limited to one per file content and one per server per [`RESTART_WINDOW`],
//! so a file that crashes every checker cannot restart servers in a loop; the
//! file is then reported as not checked.

use super::*;

/// The shortest time between two crash restarts of the same server.
const RESTART_WINDOW: Duration = Duration::from_secs(10 * 60);

/// The reason given to a pull that was still waiting on a server instance a
/// crash restart replaced. The pull did not fail on its own account: its
/// server is being replaced, which callers report as a server that is still
/// starting.
pub(crate) const RESTARTED_WHILE_PULLING_REASON: &str =
    "the language server was restarted after its checker crashed; server startup is in progress; retry shortly";

/// The checker crashed on the file and no restart was made for this content
/// of the file (for example, another file restarted the same server less than
/// [`RESTART_WINDOW`] ago).
pub(crate) const CHECKER_CRASHED_REASON: &str =
    "checker_crashed: the language server's checker crashed on this file and keeps reporting that crash";

/// The checker crashed on the file again after AFT restarted the server for
/// this content of the file.
pub(crate) const CHECKER_CRASHED_AFTER_RESTART_REASON: &str =
    "checker_crashed_after_restart: the language server's checker crashed on this file again after AFT restarted the server";

/// The crash restarts a manager has made. Each map gains at most one entry per
/// restart, and restarts are limited to one per server per
/// [`RESTART_WINDOW`], so neither grows quickly enough to need a cap.
#[derive(Debug, Default)]
pub(super) struct CheckerCrashRestarts {
    /// When each server was last restarted after a checker crash.
    last_restart: HashMap<ServerKey, Instant>,
    /// The file content (its hash; `None` when the file could not be read)
    /// each server was last restarted for, per file. A crash on the same
    /// content after the restart is reported instead of restarting again.
    restarted_content: HashMap<(ServerKey, PathBuf), Option<[u8; 32]>>,
    /// Server instances a crash restart replaced. A pull still waiting on one
    /// of them is told the server is starting rather than that it failed.
    retired_instances: HashSet<ServerInstanceId>,
}

impl CheckerCrashRestarts {
    /// Record a restart of `key` for `file` at `content`, unless one was made
    /// for that content already or the server restarted within the window.
    fn admit(
        &mut self,
        key: &ServerKey,
        file: &Path,
        content: Option<[u8; 32]>,
        now: Instant,
    ) -> bool {
        if self.restarted_for(key, file, content) {
            return false;
        }
        if self
            .last_restart
            .get(key)
            .is_some_and(|at| now.saturating_duration_since(*at) < RESTART_WINDOW)
        {
            return false;
        }
        self.last_restart.insert(key.clone(), now);
        self.restarted_content
            .insert((key.clone(), file.to_path_buf()), content);
        true
    }

    fn restarted_for(&self, key: &ServerKey, file: &Path, content: Option<[u8; 32]>) -> bool {
        self.restarted_content
            .get(&(key.clone(), file.to_path_buf()))
            .is_some_and(|restarted| *restarted == content)
    }
}

impl LspManager {
    /// Replace the server `key` with a new process after its checker crashed
    /// on `file` (the stored report for the file is a failed check), at most
    /// once per file content and once per server per [`RESTART_WINDOW`].
    /// The replacement is admitted before this returns when a language-server
    /// slot is free, so other requests see a server that is starting. When
    /// every slot is taken, the old process holds its slot until it has shut
    /// down; [`start_replacement_unlocked`] then waits for that slot and starts
    /// the replacement. Requests still waiting on the old process end at once;
    /// [`Self::pull_on_restarted_instance`] reports them as waiting for the new
    /// server. Returns whether the old server was replaced.
    pub(crate) fn restart_after_checker_crash(
        &mut self,
        key: &ServerKey,
        file: &Path,
        config: &Config,
    ) -> bool {
        let Ok(file) = canonicalize_for_lsp(file) else {
            return false;
        };
        if self
            .failed_diagnostic_producer(&file, |producer| producer == key)
            .is_none()
        {
            return false;
        }
        let Some(instance) = self.clients.get(key).map(|client| client.instance) else {
            return false;
        };
        let now = self.retry_clock.now();
        if !self
            .checker_crash_restarts
            .admit(key, &file, file_content_hash(&file), now)
        {
            return false;
        }
        slog_info!(
            "lsp restart server={} root={} instance={instance:?} reason=checker crashed on {} and keeps reporting the crash (stale Pyright evaluator after a close and reopen; fixed upstream in pyright d4b91d37b2, not in 1.1.414)",
            key.kind.id_str(),
            key.root.display(),
            file.display(),
        );
        let client = self.detach_idle_client(key);
        Self::spawn_idle_lsp_reap(vec![(key.clone(), client)]);
        self.checker_crash_restarts
            .retired_instances
            .insert(instance);
        // A full slot budget is waited for by `start_replacement_unlocked`.
        let _ = self.start_replacement(key, &file, config);
        true
    }

    /// Admit and launch a start of `key` for `file`, unless it is already
    /// starting or running.
    fn start_replacement(
        &mut self,
        key: &ServerKey,
        file: &Path,
        config: &Config,
    ) -> ReplacementStart {
        let Some(definition) = servers_for_file(file, config)
            .into_iter()
            .find(|definition| {
                server_key_for_definition(definition, file, config).as_ref() == Some(key)
            })
        else {
            return ReplacementStart::Failed;
        };
        // Ask to wait for a retiring slot: the replaced process is one.
        match self.admit_file_server_start(&definition, key, file, config, true, None) {
            FileServerStart::Retiring { releases, .. } => ReplacementStart::WaitForSlot(releases),
            FileServerStart::Failed(_) => ReplacementStart::Failed,
            start => {
                self.launch_file_server_start(key, start);
                ReplacementStart::Started
            }
        }
    }

    /// The outcome of a pull that was sent to a server instance a crash
    /// restart has since replaced, identified by the instance in its
    /// `watched_epoch`. `None` for a pull on any other instance.
    pub(super) fn pull_on_restarted_instance(
        &self,
        watched_epoch: Option<(ServerInstanceId, u64)>,
    ) -> Option<PullFileOutcome> {
        let (instance, _) = watched_epoch?;
        self.checker_crash_restarts
            .retired_instances
            .contains(&instance)
            .then(|| PullFileOutcome::RequestFailed {
                reason: RESTARTED_WHILE_PULLING_REASON.into(),
            })
    }

    /// Why `key` has no usable report for `file` after its checker crashed:
    /// whether a restart was already made for the file's current content.
    pub(crate) fn checker_crash_reason(&self, key: &ServerKey, file: &Path) -> &'static str {
        if self
            .checker_crash_restarts
            .restarted_for(key, file, file_content_hash(file))
        {
            CHECKER_CRASHED_AFTER_RESTART_REASON
        } else {
            CHECKER_CRASHED_REASON
        }
    }

    /// Whether a start of `key` is in progress.
    pub(crate) fn server_is_starting(&self, key: &ServerKey) -> bool {
        self.starting.contains_key(key)
    }
}

/// The result of asking for the replacement of a restarted server.
enum ReplacementStart {
    /// The replacement is starting or running.
    Started,
    /// Every language-server slot is taken, including the one the replaced
    /// process holds until it has shut down; wait for one to be released.
    WaitForSlot(capacity::RetiringCapacity),
    /// The server cannot be started (its start failed before, or the project
    /// closed); the caller reports the file as unanswered.
    Failed,
}

/// Make sure the server `key` that a crash restart replaced is running again,
/// without holding the manager lock while waiting: start it if no start is in
/// progress, wait for a language-server slot when all are taken, then wait
/// for the start to finish. Gives up at `deadline`. Returns whether `key` is
/// running.
pub(crate) fn start_replacement_unlocked<G>(
    lock: impl Fn() -> G,
    key: &ServerKey,
    file: &Path,
    config: &Config,
    deadline: Instant,
) -> bool
where
    G: std::ops::DerefMut<Target = LspManager>,
{
    loop {
        let start = lock().start_replacement(key, file, config);
        match start {
            ReplacementStart::Started => break,
            ReplacementStart::Failed => return false,
            ReplacementStart::WaitForSlot(releases) => {
                if !releases.wait_for_release(deadline) || Instant::now() >= deadline {
                    return false;
                }
            }
        }
    }
    let signal = lock()
        .starting
        .get(key)
        .map(|reservation| Arc::clone(&reservation.signal));
    if let Some(signal) = signal {
        wait_for_startup_outcome(&lock, &signal, deadline);
    }
    lock().has_client(key)
}

#[cfg(test)]
#[path = "checker_crash_restart_tests.rs"]
mod tests;

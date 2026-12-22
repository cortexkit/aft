//! Coordinate local foreground shells with remote checkout capture.

use super::{remote::RemoteTask, BgTask, BgTaskStatus};
use crate::bash_background::BashShell;
use crate::bash_changed_files::Capture;
use crate::bash_permissions::writes::complete_write_paths;
use crate::exec_remote::{self, types::Ran, Verdict};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tokio::sync::Notify;

const WAIT_CAP: Duration = Duration::from_secs(30);
const COMMAND_CHARS: usize = 80;

pub(super) type Overlaps = BTreeMap<String, String>;

pub(super) fn render_warning(
    metadata: &super::PersistedTask,
    note: Option<String>,
) -> Option<String> {
    let Some(remote) = metadata.remote.as_ref() else {
        return note;
    };
    let warning = &remote.capture_notes;
    if !warning.active {
        return note;
    }
    // No copied input was used by a command that never started. An unknown
    // outcome, including expired history, does not prove that it never ran.
    let never_ran = remote.pre_start_refusal.is_some()
        || match &remote.terminal {
            Some(record) => match exec_remote::grade(record) {
                Verdict::RunLocally { .. } => true,
                Verdict::Cancelled => record.ran == Some(Ran::None),
                _ => false,
            },
            None => {
                metadata.status == BgTaskStatus::Failed
                    && remote.explicit_runon
                    && remote.job_id.is_none()
            }
        };
    if never_ran {
        return note;
    }
    let commands = &warning.commands;
    let detail = match commands.first_key_value() {
        None => String::new(),
        Some((_, command)) if commands.len() == 1 => format!(" (`{command}`)"),
        Some((_, command)) => format!(" (`{command}` and {} more)", commands.len() - 1),
    };
    let warning = format!("Copied while another command in this checkout was still running{detail}; its changes may be missing from the job.");
    Some(match note {
        Some(note) => format!("{note}\n{warning}"),
        None => warning,
    })
}

/// Notes for a job about to be submitted: the files it returns, as they are now.
#[cfg(unix)]
pub(super) fn capture_notes(
    workdir: &Path,
    return_paths: &[String],
) -> crate::bash_background::persistence::RemoteCaptureNotes {
    crate::bash_background::persistence::RemoteCaptureNotes {
        return_files_submitted: super::local_edits::stamp_paths(workdir, return_paths),
        ..Default::default()
    }
}

pub(super) fn store_warning(task: &BgTask, remote: &mut RemoteTask) {
    let overlaps = task
        .runon_copy_overlaps
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !overlaps.is_empty() {
        remote.capture_notes.active = true;
        remote.capture_notes.commands.extend(overlaps.clone());
    }
}

fn short_command(command: &str) -> String {
    // Mask credentials before shortening, since a partial token may not match.
    let command = crate::log_redact::redact_command(command);
    let line = command.lines().next().unwrap_or_default();
    match line.char_indices().nth(COMMAND_CHARS) {
        Some((end, _)) => format!("{}…", &line[..end]),
        None => line.to_owned(),
    }
}

struct Command {
    harness: Option<String>,
    session: String,
    workdir: PathBuf,
    overlap: Overlap,
}

#[derive(Clone)]
struct Overlap {
    short_line: String,
    changes: Option<Arc<Capture>>,
    write_paths: Option<Arc<[PathBuf]>>,
}

struct CopyWindow {
    harness: Option<String>,
    session: String,
    checkout: PathBuf,
    overlaps: BTreeMap<String, Overlap>,
}

impl CopyWindow {
    fn includes(&self, command: &Command) -> bool {
        self.harness == command.harness
            && self.session == command.session
            && command.workdir.starts_with(&self.checkout)
    }
}

#[derive(Default)]
struct Activity {
    foreground: HashMap<String, Command>,
    copying: HashMap<u64, CopyWindow>,
    next_copy: u64,
}

static ACTIVITY: LazyLock<Mutex<Activity>> = LazyLock::new(Mutex::default);
static FINISHED: Notify = Notify::const_new();

fn activity() -> MutexGuard<'static, Activity> {
    ACTIVITY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub(super) fn track_local(task: &BgTask, workdir: &Path, command: &str, shell: BashShell) {
    task.local_capture_command
        .get_or_init(|| LocalCommand::start(task, workdir, command, shell));
}

pub(super) struct LocalCommand(String);

impl LocalCommand {
    pub(super) fn start(task: &BgTask, workdir: &Path, command: &str, shell: BashShell) -> Self {
        let workdir = super::canonicalized_path(workdir);
        let write_paths = if shell == BashShell::Bash {
            complete_write_paths(command, &workdir).map(Arc::from)
        } else {
            None
        };
        let command = Command {
            harness: task.db_harness.clone(),
            session: task.session_id.clone(),
            workdir,
            overlap: Overlap {
                short_line: short_command(command),
                changes: task.changed_files.clone(),
                write_paths,
            },
        };
        let mut activity = activity();
        for copy in activity.copying.values_mut() {
            // Record the start even if the command ends before the window closes.
            if copy.includes(&command) {
                copy.overlaps
                    .insert(task.task_id.clone(), command.overlap.clone());
            }
        }
        activity.foreground.insert(task.task_id.clone(), command);
        Self(task.task_id.clone())
    }

    pub(super) fn finish(&self) {
        if activity().foreground.remove(&self.0).is_some() {
            FINISHED.notify_waiters();
        }
    }
}

impl Drop for LocalCommand {
    fn drop(&mut self) {
        self.finish();
    }
}

#[derive(Clone)]
pub(crate) struct Submission {
    task: Arc<BgTask>,
    checkout: PathBuf,
}

impl Submission {
    pub(super) fn new(task: Arc<BgTask>, checkout: &Path) -> Self {
        Self {
            task,
            checkout: checkout.to_owned(),
        }
    }

    pub(crate) async fn before_send(&self) -> Result<Copy, crate::exec_remote::Error> {
        let started = Instant::now();
        #[cfg(any(test, feature = "test-support"))]
        let test = TEST_WAITS.lock().unwrap().get(&self.checkout).cloned();
        let deadline = tokio::time::Instant::now() + WAIT_CAP;
        let cap_reached = || {
            #[cfg(any(test, feature = "test-support"))]
            if let Some(test) = &test {
                return *test.expired.borrow();
            }
            tokio::time::Instant::now() >= deadline
        };
        let mut window = CopyWindow {
            harness: self.task.db_harness.clone(),
            session: self.task.session_id.clone(),
            checkout: self.checkout.clone(),
            overlaps: BTreeMap::new(),
        };
        let mut waited_for = BTreeSet::new();
        let (id, cap_hit) = loop {
            let finished = FINISHED.notified();
            let cancelled = self.task.remote_cancel_notify.notified();
            if self.task.state.lock().map_or(true, |state| {
                state.metadata.is_terminal()
                    || state
                        .metadata
                        .remote
                        .as_ref()
                        .is_none_or(|remote| remote.cancel_requested)
            }) {
                return Err(crate::exec_remote::Error::CancelledBeforeCapture);
            }
            {
                let mut activity = activity();
                let matching = activity
                    .foreground
                    .iter()
                    .filter(|(_, command)| window.includes(command));
                let mut running = false;
                for (id, _) in matching.clone() {
                    running = true;
                    waited_for.insert(id.clone());
                }
                let cap_hit = running && cap_reached();
                if !running || cap_hit {
                    // Start observing under the same lock as the last foreground check,
                    // so no command can start between checking and arming the window.
                    if cap_hit {
                        window.overlaps = matching
                            .map(|(id, command)| (id.clone(), command.overlap.clone()))
                            .collect();
                    }
                    let id = activity.next_copy;
                    activity.next_copy += 1;
                    activity.copying.insert(id, window);
                    break (id, cap_hit);
                }
            }
            #[cfg(any(test, feature = "test-support"))]
            if let Some(test) = &test {
                test.started.notify_one();
            }
            tokio::select! {
                biased;
                _ = cancelled => {},
                _ = finished => {},
                _ = async {
                    #[cfg(any(test, feature = "test-support"))]
                    if let Some(test) = &test {
                        let mut expired = test.expired.subscribe();
                        expired.wait_for(|&expired| expired).await.unwrap();
                        return;
                    }
                    tokio::time::sleep_until(deadline).await;
                } => {},
            }
        };
        if !waited_for.is_empty() {
            crate::slog_info!(
                "runon: foreground capture wait task_id={} waited_ms={} other_task_ids={waited_for:?} cap_hit={cap_hit}",
                self.task.task_id,
                started.elapsed().as_millis(),
            );
        }
        Ok(Copy {
            id,
            task: Arc::clone(&self.task),
        })
    }
}

// The runner copies at the start of exec.run, before sending progress. Stop
// observing at the first progress record, or at acceptance or termination if
// the runner sends no progress.
pub(crate) struct Copy {
    id: u64,
    task: Arc<BgTask>,
}

impl Copy {
    pub(crate) fn discard(self) {
        activity().copying.remove(&self.id);
    }
}

impl Drop for Copy {
    fn drop(&mut self) {
        let window = activity().copying.remove(&self.id);
        if let Some(window) = window {
            // Don't wait for commands or their watcher flush on the remote
            // stream. Clear an overlap when the command has no write targets in
            // the checkout or a completed, gap-free report shows no changes.
            let overlaps: Overlaps = window
                .overlaps
                .into_iter()
                .filter(|(_, overlap)| {
                    let outside_checkout = overlap.write_paths.as_ref().is_some_and(|paths| {
                        paths.iter().all(|path| !path.starts_with(&window.checkout))
                    });
                    !outside_checkout
                        && !overlap.changes.as_ref().is_some_and(|changes| {
                            changes.finished_without_worktree_changes(&window.checkout)
                        })
                })
                .map(|(id, overlap)| (id, overlap.short_line))
                .collect();
            if overlaps.is_empty() {
                return;
            }
            self.task
                .runon_copy_overlaps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .extend(overlaps);
        }
    }
}

#[cfg(any(test, feature = "test-support"))]
#[derive(Clone)]
struct TestWait {
    started: Arc<Notify>,
    expired: tokio::sync::watch::Sender<bool>,
}

#[cfg(any(test, feature = "test-support"))]
static TEST_WAITS: LazyLock<Mutex<HashMap<PathBuf, TestWait>>> = LazyLock::new(Mutex::default);

#[cfg(any(test, feature = "test-support"))]
pub struct CaptureWaitGate {
    checkout: PathBuf,
    wait: TestWait,
}

#[cfg(any(test, feature = "test-support"))]
impl CaptureWaitGate {
    pub async fn wait_started(&self) {
        tokio::time::timeout(Duration::from_secs(30), self.wait.started.notified())
            .await
            .expect("runon must wait for the foreground editor");
    }

    pub fn expire(&self) {
        self.wait.expired.send_replace(true);
    }
}

#[cfg(any(test, feature = "test-support"))]
impl Drop for CaptureWaitGate {
    fn drop(&mut self) {
        TEST_WAITS.lock().unwrap().remove(&self.checkout);
        self.expire();
    }
}

#[cfg(any(test, feature = "test-support"))]
/// Keep the capture deadline under test control, independent of the worker thread's clock.
pub fn control_test_capture_wait(checkout: &Path) -> CaptureWaitGate {
    let checkout = super::canonicalized_path(checkout);
    let wait = TestWait {
        started: Arc::new(Notify::new()),
        expired: tokio::sync::watch::Sender::new(false),
    };
    TEST_WAITS
        .lock()
        .unwrap()
        .insert(checkout.clone(), wait.clone());
    CaptureWaitGate { checkout, wait }
}

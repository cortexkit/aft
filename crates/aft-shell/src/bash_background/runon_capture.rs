//! Coordinate local foreground shells with remote checkout capture.

use super::{remote::RemoteTask, BgTask, BgTaskStatus};
use crate::bash_background::{BashShell, EarlierStepCall};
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

pub(super) type Overlaps = BTreeMap<String, CopyOverlap>;

/// A local command that may have changed files while a job's copy was made.
pub(super) struct CopyOverlap {
    short_line: String,
    started_at_ms: u64,
    after_progress: bool,
}

pub(super) fn render_warning(
    metadata: &super::PersistedTask,
    note: Option<String>,
) -> Option<String> {
    let Some(remote) = metadata.remote.as_ref() else {
        return note;
    };
    let warning = &remote.capture_notes;
    if !warning.active && !warning.staged_changes {
        return note;
    }
    // No copied input was used by a command that never started. An unknown
    // outcome, including expired history, does not prove that it never ran.
    let never_ran = metadata.local_fallback_started
        || remote.pre_start_refusal.is_some()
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
    let mut note = note;
    if warning.staged_changes {
        let line = "Note: the build server got your working files, not Git's staging area. Run checks of staged changes on this computer.";
        note = Some(match note {
            Some(note) => format!("{note}\n{line}"),
            None => line.to_owned(),
        });
    }
    if !warning.active {
        return note;
    }
    let commands = &warning.commands;
    // An entry without text is a call that has no local command to name.
    let detail = match commands.values().find(|command| !command.is_empty()) {
        None => String::new(),
        Some(command) if commands.len() == 1 => format!(" (`{command}`)"),
        Some(command) => format!(" (`{command}` and {} more)", commands.len() - 1),
    };
    let warning = format!("Copied while another command in this checkout was still running{detail}; its changes may be missing from the job.");
    Some(match note {
        Some(note) => format!("{note}\n{warning}"),
        None => warning,
    })
}

/// Notes for a job about to be submitted: the files it returns, as they are now.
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
    // The check for staged changes may still run when the job is accepted. Its
    // answer then comes with the job's end.
    let mut probe = task
        .staged_probe
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some(answer) = probe.as_ref().map(std::sync::mpsc::Receiver::try_recv) {
        if answer != Err(std::sync::mpsc::TryRecvError::Empty) {
            *probe = None;
            remote.capture_notes.staged_changes = answer.unwrap_or(false);
        }
    }
    drop(probe);
    let overlaps = task
        .runon_copy_overlaps
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let notes = &mut remote.capture_notes;
    let copied_at_ms = notes.inputs_captured_at_ms;
    for (id, overlap) in overlaps.iter() {
        // Without a reported time, the first progress record stands in for it.
        if copied_at_ms.map_or(!overlap.after_progress, |at| overlap.started_at_ms < at) {
            notes.active = true;
            notes
                .commands
                .insert(id.clone(), overlap.short_line.clone());
            notes
                .command_starts
                .insert(id.clone(), overlap.started_at_ms);
        }
    }
    // The time can arrive after a command was already noted without it.
    if let Some(at) = copied_at_ms.filter(|_| !notes.commands.is_empty()) {
        let starts = &notes.command_starts;
        notes
            .commands
            .retain(|id, _| starts.get(id).is_none_or(|started| *started < at));
        notes.active = !notes.commands.is_empty();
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
    started_at_ms: u64,
    /// It started after the job's first progress record.
    after_progress: bool,
    changes: Option<Arc<Capture>>,
    write_paths: Option<Arc<[PathBuf]>>,
}

struct CopyWindow {
    harness: Option<String>,
    session: String,
    checkout: PathBuf,
    progress_seen: bool,
    overlaps: BTreeMap<String, Overlap>,
    opened_at_ms: u64,
    /// Earlier calls of the job's model step that were still unfinished when
    /// the window opened and had not started a shell command on this machine.
    step_calls: Vec<Arc<EarlierStepCall>>,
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
    /// Running commands that moved to the background. Jobs neither wait for
    /// them nor warn about them, unless they belong to the job's model step.
    promoted: HashMap<String, Command>,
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

#[cfg(unix)]
pub(super) fn track_local(task: &BgTask, workdir: &Path, command: &str, shell: BashShell) {
    task.local_capture_command
        .get_or_init(|| LocalCommand::start(task, workdir, command, shell));
}

pub(super) struct LocalCommand(String);

impl LocalCommand {
    #[cfg(unix)]
    pub(super) fn start(task: &BgTask, workdir: &Path, command: &str, shell: BashShell) -> Self {
        Self::start_before_task(
            &task.task_id,
            task.db_harness.clone(),
            &task.session_id,
            task.changed_files.clone(),
            workdir,
            command,
            shell,
        )
    }

    /// Like `start`, for a command whose process runs before its task is
    /// registered, as piped commands on Windows do.
    pub(super) fn start_before_task(
        task_id: &str,
        harness: Option<String>,
        session: &str,
        changes: Option<Arc<Capture>>,
        workdir: &Path,
        command: &str,
        shell: BashShell,
    ) -> Self {
        let workdir = super::canonicalized_path(workdir);
        let write_paths = if shell == BashShell::Bash {
            complete_write_paths(command, &workdir).map(Arc::from)
        } else {
            None
        };
        let command = Command {
            harness,
            session: session.to_owned(),
            workdir,
            overlap: Overlap {
                short_line: short_command(command),
                started_at_ms: super::unix_millis(),
                after_progress: false,
                changes,
                write_paths,
            },
        };
        let mut activity = activity();
        for copy in activity.copying.values_mut() {
            // Record the start even if the command ends before the window closes.
            if copy.includes(&command) {
                let mut overlap = command.overlap.clone();
                overlap.after_progress = copy.progress_seen;
                copy.overlaps.insert(task_id.to_owned(), overlap);
            }
        }
        activity.foreground.insert(task_id.to_owned(), command);
        Self(task_id.to_owned())
    }

    pub(super) fn finish(&self) {
        let mut activity = activity();
        activity.promoted.remove(&self.0);
        if activity.foreground.remove(&self.0).is_some() {
            FINISHED.notify_waiters();
        }
    }

    pub(super) fn promote(&self) {
        let mut activity = activity();
        if let Some(command) = activity.foreground.remove(&self.0) {
            activity.promoted.insert(self.0.clone(), command);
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
            // Local commands are matched by their resolved folder, which on
            // Windows is spelled differently from the one in the request.
            checkout: super::canonicalized_path(checkout),
        }
    }

    /// Record the earlier calls of the job's model step that still run as the
    /// window opens. Unlike other commands of the session, they count wherever
    /// they were started: a command can write into this checkout from another
    /// project's folder.
    fn note_step_calls(&self, activity: &Activity, window: &mut CopyWindow) {
        window.opened_at_ms = super::unix_millis();
        let calls = self.task.earlier_step_calls.get().into_iter().flatten();
        for call in calls.filter(|call| !call.is_finished()) {
            let Some(task_id) = call.local_task() else {
                window.step_calls.push(Arc::clone(call));
                continue;
            };
            // A command in neither map has ended, and only its reply is due.
            let running = activity.foreground.get(task_id);
            if let Some(command) = running.or_else(|| activity.promoted.get(task_id)) {
                window
                    .overlaps
                    .insert(task_id.to_owned(), command.overlap.clone());
            }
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
            progress_seen: false,
            overlaps: BTreeMap::new(),
            opened_at_ms: 0,
            step_calls: Vec::new(),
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
                    self.note_step_calls(&activity, &mut window);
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

// Observes local commands from the submission until the build server says it has
// copied the files, or until acceptance or the end if it never says so. A server
// that doesn't report the time gives no sign that is better than its first
// progress record. It can send that record before it copies, so a command that
// starts between the two goes unnoticed.
pub(crate) struct Copy {
    id: u64,
    task: Arc<BgTask>,
}

impl Copy {
    pub(crate) fn progress_seen(&self) {
        if let Some(window) = activity().copying.get_mut(&self.id) {
            window.progress_seen = true;
        }
    }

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
            let checkout = super::remote::compared_path(window.checkout.clone());
            let mut overlaps: Overlaps = window
                .overlaps
                .into_iter()
                .filter(|(_, overlap)| {
                    let outside_checkout = overlap
                        .write_paths
                        .as_ref()
                        .is_some_and(|paths| paths.iter().all(|path| !path.starts_with(&checkout)));
                    !outside_checkout
                        && !overlap.changes.as_ref().is_some_and(|changes| {
                            changes.finished_without_worktree_changes(&window.checkout)
                        })
                })
                .map(|(id, overlap)| {
                    let overlap = CopyOverlap {
                        short_line: overlap.short_line,
                        started_at_ms: overlap.started_at_ms,
                        after_progress: overlap.after_progress,
                    };
                    (id, overlap)
                })
                .collect();
            for (index, call) in window.step_calls.iter().enumerate() {
                // A call that started its command in this checkout during the
                // window is already listed under its task.
                if call
                    .local_task()
                    .is_some_and(|id| overlaps.contains_key(id))
                {
                    continue;
                }
                let overlap = CopyOverlap {
                    short_line: String::new(),
                    started_at_ms: window.opened_at_ms,
                    after_progress: false,
                };
                overlaps.insert(format!("step-call-{index}"), overlap);
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bash_background::registry::remote::fixture::persist_accepted_with_snapshot;

    fn overlap(started_at_ms: u64, after_progress: bool) -> CopyOverlap {
        CopyOverlap {
            short_line: format!("started at {started_at_ms}"),
            started_at_ms,
            after_progress,
        }
    }

    #[test]
    fn a_reported_copy_time_decides_which_commands_the_warning_names() {
        for (copied_at_ms, named) in [
            // Unknown: the first progress record stands in for the time.
            (None, vec!["early"]),
            (Some(150), vec!["early"]),
            (Some(250), vec!["early", "late"]),
            (Some(100), vec![]),
        ] {
            // The time is known at acceptance, or arrives after it.
            for reported_late in [false, true] {
                let dir = tempfile::tempdir().unwrap();
                let (registry, task_id, paths) =
                    persist_accepted_with_snapshot(dir.path(), dir.path().join("unused"), "true");
                let task = registry.task(&task_id).unwrap();
                task.runon_copy_overlaps.lock().unwrap().extend([
                    ("early".to_owned(), overlap(100, false)),
                    ("late".to_owned(), overlap(200, true)),
                ]);
                let mut metadata =
                    crate::bash_background::persistence::read_task(&paths.json).unwrap();
                let remote = metadata.remote.as_mut().unwrap();
                if reported_late {
                    store_warning(&task, remote);
                }
                remote.capture_notes.inputs_captured_at_ms = copied_at_ms;
                store_warning(&task, remote);
                let context = format!("copied at {copied_at_ms:?}, late {reported_late}");
                let names: Vec<_> = remote.capture_notes.commands.keys().collect();
                assert_eq!(names, named, "{context}");
                assert_eq!(
                    render_warning(&metadata, None).is_some(),
                    !named.is_empty(),
                    "{context}"
                );
            }
        }
    }
}

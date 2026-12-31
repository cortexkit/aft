use super::super::persistence::{
    read_exit_marker, resolve_task_layout, PersistedTask, TaskLayout, TaskPaths,
};
use super::verified_kill::{self, GroupEvidence};
use super::{BgTask, BgTaskRegistry, BgTaskStatus};

#[cfg(feature = "test-support")]
thread_local! {
    static TEST_SUPERVISOR: std::cell::RefCell<Option<std::path::PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn with_supervisor_for_test<T>(path: std::path::PathBuf, run: impl FnOnce() -> T) -> T {
    struct Restore(Option<std::path::PathBuf>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_SUPERVISOR.with(|path| path.replace(self.0.take()));
        }
    }
    let _restore = Restore(TEST_SUPERVISOR.with(|slot| slot.replace(Some(path))));
    run()
}
use crate::local_secret::helper::Connection;
use crate::local_secret::program_door::results::{
    read_results, InputWarning, ResultSlot, StartAudit, StartOutcome, StartResult, Visibility,
};
use crate::local_secret::program_door::{OmittedNames, PreparedStart, Receipt, SUPERVISOR_ARG};
use crate::local_secret::refusal::SudoRefusal;
use aft_base::pinned_dir::PinnedDir;
use aft_base::process_identity::ProcessIdentity;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

const PREFIX: &str = "door-start-";

// Store this beside the main task record, with the same protection. Credentials
// deliberately leaves that store writable and does not restrict a main command's
// signals. Live Stop uses only AFT's in-memory ownership; after a restart the
// records can only end a process whose birth and group still match.
#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    process: ProcessIdentity,
    pgid: i32,
    #[serde(skip)]
    receipt: Option<Arc<Receipt>>,
    #[cfg(target_os = "linux")]
    unit: Option<String>,
}

type Starts = BTreeMap<String, Record>;

fn live_starts() -> MutexGuard<'static, HashMap<PathBuf, Starts>> {
    static LIVE: OnceLock<Mutex<HashMap<PathBuf, Starts>>> = OnceLock::new();
    LIVE.get_or_init(Default::default)
        .lock()
        .unwrap_or_else(|error| error.into_inner())
}

fn remember(paths: &TaskPaths, number: String, record: Record) {
    live_starts()
        .entry(paths.control_dir.clone())
        .or_default()
        .insert(number, record);
}

fn forget(control: &Path, number: &str) {
    let mut live = live_starts();
    if let Some(starts) = live.get_mut(control) {
        starts.remove(number);
        if starts.is_empty() {
            live.remove(control);
        }
    }
}

fn valid_number(number: &str) -> bool {
    number.len() == 16
        && number
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn verified_record(paths: &TaskPaths, number: &str, record: &Record) -> bool {
    // SAFETY: getpgrp only reads the calling process's group number.
    let own_group = unsafe { libc::getpgrp() };
    if !valid_number(number)
        || record.pgid <= 1
        || record.pgid == own_group
        || record.process.pid == std::process::id()
        || u32::try_from(record.pgid) != Ok(record.process.pid)
    {
        return false;
    }
    #[cfg(target_os = "linux")]
    if let Some(unit) = &record.unit {
        if !super::super::task_scope::scope_unit(&scope_id(paths, number))
            .is_ok_and(|expected| &expected == unit)
        {
            return false;
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = paths;
    super::super::process::is_running_in_group(&record.process, record.pgid)
}

#[cfg(target_os = "linux")]
fn scope_id(paths: &TaskPaths, number: &str) -> String {
    format!("{}-door-{number}", paths.task_id)
}

fn control(paths: &TaskPaths) -> io::Result<std::sync::Arc<PinnedDir>> {
    let task = resolve_task_layout(&paths.session_dir, &paths.task_id)?;
    if task.paths.layout != TaskLayout::Directory || task.paths.control_dir != paths.control_dir {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(task.dirs.control)
}

fn result_owner() -> Option<&'static ProcessIdentity> {
    static OWNER: OnceLock<Option<ProcessIdentity>> = OnceLock::new();
    OWNER
        .get_or_init(|| ProcessIdentity::of(std::process::id()))
        .as_ref()
}

fn saved_door_results(
    metadata: &PersistedTask,
    paths: &TaskPaths,
    warn: bool,
) -> Option<Vec<StartResult>> {
    let mut allowed = metadata.program_door_results.clone()?;
    if allowed.is_empty() {
        return Some(allowed);
    }
    let owned_here = metadata
        .program_door_result_owner
        .as_ref()
        .zip(result_owner())
        .is_some_and(|(saved, current)| current.same_process(saved));
    let live = live_starts()
        .get(&paths.control_dir)
        .cloned()
        .unwrap_or_default();
    if owned_here || live.values().any(|entry| entry.receipt.is_some()) {
        for start in &mut allowed {
            if let Some(receipt) = live
                .get(&start.start_id)
                .and_then(|entry| entry.receipt.as_ref())
            {
                start.outcome = receipt.outcome().unwrap_or(StartOutcome::OutcomeUnknown);
            }
        }
        return Some(allowed);
    }

    let storage = super::super::persistence::door_result_storage(metadata, &paths.session_dir)?;
    let mut evidence: BTreeMap<_, _> = read_results(storage, &paths.task_id)
        .into_iter()
        .map(|record| (record.start_id.clone(), record))
        .collect();
    for start in &mut allowed {
        (start.outcome, start.input_warning) = match evidence.remove(&start.start_id) {
            Some(result)
                if start.task_id == result.task_id
                    && start.shown_call == result.shown_call
                    && start.visibility == result.visibility =>
            {
                (result.outcome, result.input_warning)
            }
            _ => {
                if warn {
                    tracing::warn!("no result was found for a program that was allowed to start");
                }
                (StartOutcome::OutcomeUnknown, None)
            }
        };
    }
    if warn && !evidence.is_empty() {
        tracing::warn!("results of program starts that AFT did not allow were ignored");
    }
    Some(allowed)
}

pub(super) fn restore_door_results(metadata: &mut PersistedTask, paths: &TaskPaths) -> bool {
    let Some(results) = saved_door_results(metadata, paths, true) else {
        return false;
    };
    // The AFT record supplies the list of allowed starts; a supervisor result
    // can settle one of them but cannot insert or remove a start.
    if metadata.program_door_results.as_deref().unwrap_or_default() == results.as_slice() {
        false
    } else {
        metadata.program_door_results = Some(results);
        true
    }
}

pub(super) fn rendered_door_results(
    metadata: &PersistedTask,
    paths: Option<&TaskPaths>,
) -> Option<String> {
    let results = paths.and_then(|paths| saved_door_results(metadata, paths, false));
    let results = results
        .as_deref()
        .or(metadata.program_door_results.as_deref())?;
    // A loop can start the same call many times. Saying each line once is enough.
    let mut lines = Vec::new();
    let stopped = matches!(
        metadata.status,
        BgTaskStatus::Killed | BgTaskStatus::TimedOut
    );
    for start in results {
        if let Some(line) = start.reply_line().filter(|line| !lines.contains(line)) {
            lines.push(line);
        }
        if !stopped && start.outcome == StartOutcome::Executed {
            let warning = start.input_warning.as_ref().map(InputWarning::line);
            if let Some(line) = warning.filter(|line| !lines.contains(line)) {
                lines.push(line);
            }
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

pub(super) fn recover_door_starts(metadata: &PersistedTask, paths: &TaskPaths) {
    let Some(owner) = &metadata.launch_owner else {
        return;
    };
    if ProcessIdentity::of(owner.pid).is_some_and(|current| current.same_process(owner))
        || live_starts().contains_key(&paths.control_dir)
    {
        return;
    }
    let Ok(control) = control(paths) else { return };
    let Ok(entries) = control.unix_entries() else {
        return;
    };
    let mut recovered = Starts::new();
    for (name, _) in entries.flatten() {
        let Some(number) = name
            .to_str()
            .and_then(|name| name.strip_prefix(PREFIX))
            .filter(|n| valid_number(n))
        else {
            continue;
        };
        let Ok(file) = control.open_file(&name, false) else {
            continue;
        };
        if !file.metadata().is_ok_and(|metadata| metadata.len() < 8192) {
            continue;
        }
        let Ok(record) = serde_json::from_reader::<_, Record>(file) else {
            continue;
        };
        if verified_record(paths, number, &record) {
            recovered.insert(number.to_owned(), record);
        }
    }
    if !recovered.is_empty() {
        live_starts()
            .entry(paths.control_dir.clone())
            .or_insert(recovered);
    }
}

impl BgTaskRegistry {
    pub(super) fn cleanup_door_record(
        &self,
        record: &super::super::persistence::TaskRecordRef,
        terminal_only: bool,
    ) {
        let Ok(task) = resolve_task_layout(&record.session_dir, &record.task_id) else {
            return;
        };
        let has_exit_marker = read_exit_marker(&task.paths).is_ok_and(|marker| marker.is_some());
        if terminal_only && !record.terminal && !has_exit_marker {
            return;
        }
        let Ok(metadata) = super::super::persistence::reread_storage_task_record(record) else {
            return;
        };
        recover_door_starts(&metadata, &task.paths);
        if !terminal_only || metadata.is_terminal() || has_exit_marker {
            let reason = if terminal_only {
                "startup_terminal_door_cleanup"
            } else {
                "module_shutdown"
            };
            self.terminate_door_starts(&task.paths, reason);
        }
    }

    pub(super) fn finish_door_stop(&self, task: &BgTask, reason: &str) -> DoorStop {
        let mut stop = self.terminate_door_starts(&task.paths, reason);
        if let Some(root) = stop.root.take() {
            let mut db = super::DeferredDbWrites::new(self, task);
            if let Ok(mut state) = task.lock_state() {
                state.metadata.sudo_refusal = Some(root);
                if let Err(error) = self.persist_task_locked(task, &state.metadata, &mut db) {
                    stop.warning =
                        verified_kill::join_kill_warnings(stop.warning, Some(error.to_string()));
                }
            }
        }
        stop
    }

    /// Hand off an authorized start. Call from blocking work, not the frame
    /// loop. Returning success means the supervisor, not AFT, owns the socket.
    pub fn start_door_program(
        &self,
        task: &Arc<BgTask>,
        start: PreparedStart,
        connection: &Connection,
        omitted: &OmittedNames,
        audit: StartAudit,
    ) -> io::Result<()> {
        self.start_door_program_with(task, start, connection, omitted, audit, || Ok(()))
    }

    /// Prepares the start and then asks `permission` for the last word. What it
    /// returns is held until the program has been let go, and no longer: the
    /// task's database row is written after that, so it may hold the database.
    pub(super) fn start_door_program_with<P>(
        &self,
        task: &Arc<BgTask>,
        mut start: PreparedStart,
        connection: &Connection,
        omitted: &OmittedNames,
        mut audit: StartAudit,
        permission: impl FnOnce() -> io::Result<P>,
    ) -> io::Result<()> {
        let owner = result_owner().ok_or(io::ErrorKind::NotFound)?;
        let control = control(&task.paths)?;
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
        let number = format!("{:016x}", u64::from_ne_bytes(random));
        let name = std::ffi::OsString::from(format!("{PREFIX}{number}"));
        let program = start.program().to_owned();
        let allowed = start.prepare_result(&task.paths.task_id, &number)?;
        let omitted_names = start.omitted().to_vec();
        #[cfg(not(feature = "test-support"))]
        let executable = crate::pinned_executable::path()?;
        #[cfg(feature = "test-support")]
        let executable = TEST_SUPERVISOR
            .with(|path| path.borrow().clone())
            .map_or_else(crate::pinned_executable::path, Ok)?;
        let args = [std::ffi::OsString::from(SUPERVISOR_ARG)];
        #[cfg(target_os = "linux")]
        let scope_id = scope_id(&task.paths, &number);
        #[cfg(target_os = "linux")]
        let scope_launch = {
            let (runtime, memory) = {
                let state = task.lock_state().map_err(|_| io::ErrorKind::Other)?;
                (
                    state.metadata.task_scope_runtime_ms,
                    state.metadata.memory_policy.as_ref().map(|limit| limit.mib),
                )
            };
            if let Some(runtime) = runtime {
                use super::super::task_scope::ScopePolicy;
                use std::time::Duration;
                let storage = super::super::persistence::task_store_root(&task.paths.session_dir)
                    .ok_or(io::ErrorKind::InvalidInput)?;
                let policy = ScopePolicy {
                    max_runtime: Duration::from_millis(runtime),
                };
                Some(
                    self.inner
                        .task_scopes
                        .prepare(
                            policy,
                            &scope_id,
                            super::super::HardKill::Default,
                            memory,
                            storage,
                        )
                        .map_err(io::Error::other)?
                        .ok_or(io::ErrorKind::Unsupported)?,
                )
            } else {
                None
            }
        };
        #[cfg(target_os = "linux")]
        let (executable, args) = if let Some(scope) = &scope_launch {
            scope.argv(&executable, &args, false)
        } else {
            (executable, args.to_vec())
        };
        let mut command = Command::new(executable);
        command.args(args);
        let mut staged = start.stage(connection, command)?;
        let receipt = Arc::new(staged.receipt()?);
        let process = ProcessIdentity::of(staged.pid).ok_or(io::ErrorKind::NotFound)?;
        let pgid = i32::try_from(staged.pid).map_err(io::Error::other)?;
        if !super::super::process::is_running_in_group(&process, pgid) {
            return Err(io::ErrorKind::NotFound.into());
        }
        let record = Record {
            process,
            pgid,
            receipt: Some(receipt.clone()),
            #[cfg(target_os = "linux")]
            unit: scope_launch
                .as_ref()
                .map(|scope| {
                    scope
                        .await_placement(staged.pid, std::time::Duration::from_secs(1))
                        .map_err(io::Error::other)?;
                    super::super::task_scope::scope_unit(&scope_id)
                })
                .transpose()?,
        };
        {
            // Stop publishes Killing under this lock before inspecting the
            // records. The exit marker catches a shell the watchdog hasn't reaped.
            let mut db = super::DeferredDbWrites::new(self, task);
            // Declared after `db`, so it is given back before the row is written.
            let _permission = permission()?;
            let mut state = task.lock_state().map_err(|_| io::ErrorKind::Other)?;
            if !matches!(
                state.metadata.status,
                BgTaskStatus::Starting | BgTaskStatus::Running
            ) || state.kill_in_flight
                || read_exit_marker(&task.paths)?.is_some()
            {
                return Err(io::ErrorKind::Interrupted.into());
            }
            connection.while_door_live(|| {
                let mut file = control.open_new_file(&name)?;
                let write = (|| {
                    file.write_all(&serde_json::to_vec(&record)?)?;
                    state.metadata.program_door_result_owner = Some(owner.clone());
                    state
                        .metadata
                        .program_door_results
                        .get_or_insert_with(Vec::new)
                        .push(allowed);
                    if let Err(error) = self.persist_task_locked(task, &state.metadata, &mut db) {
                        if let Some(starts) = &mut state.metadata.program_door_results {
                            starts.pop();
                        }
                        return Err(error);
                    }
                    remember(&task.paths, number.clone(), record);
                    if let Err(error) = staged.release(omitted.notices(&program, &omitted_names)) {
                        if let Some(start) = state
                            .metadata
                            .program_door_results
                            .as_mut()
                            .and_then(|starts| starts.last_mut())
                        {
                            start.outcome = StartOutcome::ApprovedNotExecuted;
                        }
                        let _ = self.persist_task_locked(task, &state.metadata, &mut db);
                        return Err(error);
                    }
                    Ok(())
                })();
                if write.is_err() {
                    forget(&task.paths.control_dir, &number);
                    let _ = control.remove_file(&name);
                }
                write
            })?;
        }
        let registry = self.clone();
        let task = task.clone();
        let report = audit.report.take();
        let start_receipt = receipt.clone();
        staged.reap(
            move || {
                if let Some(report) = report {
                    report.finish(start_receipt.wait_for_outcome());
                }
            },
            move |status| {
                let outcome = receipt.outcome().unwrap_or(StartOutcome::OutcomeUnknown);
                registry.save_door_result(&task, &number, outcome, None);
                audit.settle(&program, outcome);
                if status.is_some() {
                    forget(control.path(), &number);
                    let _ = control.remove_file(&name);
                }
            },
        );
        Ok(())
    }

    fn save_door_result(
        &self,
        task: &BgTask,
        start_id: &str,
        outcome: StartOutcome,
        input_warning: Option<InputWarning>,
    ) {
        let mut db = super::DeferredDbWrites::new(self, task);
        let Ok(mut state) = task.lock_state() else {
            return;
        };
        let start = state
            .metadata
            .program_door_results
            .as_mut()
            .and_then(|starts| starts.iter_mut().find(|start| start.start_id == start_id));
        if let Some(start) =
            start.filter(|start| start.outcome != outcome || start.input_warning != input_warning)
        {
            start.outcome = outcome;
            start.input_warning = input_warning;
            if let Err(error) = self.persist_task_locked(task, &state.metadata, &mut db) {
                tracing::warn!(error = %error, "the result of a started program could not be saved");
            }
        }
    }

    /// Record the risk before asking: an answer can arrive after this daemon
    /// has detached, and the per-start result is not written until sudo ends.
    pub(crate) fn mark_door_password_request(&self, task: &BgTask) -> io::Result<()> {
        let mut db = super::DeferredDbWrites::new(self, task);
        let mut state = task.lock_state().map_err(|_| io::ErrorKind::Other)?;
        if !matches!(
            state.metadata.status,
            BgTaskStatus::Starting | BgTaskStatus::Running
        ) || state.kill_in_flight
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        state.metadata.program_door_may_have_password = Some(true);
        self.persist_task_locked(task, &state.metadata, &mut db)
    }

    pub(crate) fn start_door_sudo(
        &self,
        task: &Arc<BgTask>,
        connection: &Connection,
        storage: &Path,
        shown: &str,
        visibility: Visibility,
        launch: impl FnOnce() -> io::Result<crate::posix_spawn::Child>,
    ) -> io::Result<(
        crate::posix_spawn::Child,
        Box<dyn FnOnce(bool, Option<InputWarning>) + Send>,
    )> {
        let owner = result_owner().ok_or(io::ErrorKind::NotFound)?;
        let control = control(&task.paths)?;
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
        let number = format!("{:016x}", u64::from_ne_bytes(random));
        let name = std::ffi::OsString::from(format!("{PREFIX}{number}"));
        let slot = ResultSlot::new(storage, &task.paths.task_id, &number, visibility)?;
        let shown = shown.to_owned();
        let mut db = super::DeferredDbWrites::new(self, task);
        let mut state = task.lock_state().map_err(|_| io::ErrorKind::Other)?;
        if !matches!(
            state.metadata.status,
            BgTaskStatus::Starting | BgTaskStatus::Running
        ) || state.kill_in_flight
            || state.metadata.program_door_may_have_password != Some(true)
            || read_exit_marker(&task.paths)?.is_some()
        {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let child = connection.while_door_live(|| {
            state.metadata.program_door_result_owner = Some(owner.clone());
            let starts = state
                .metadata
                .program_door_results
                .get_or_insert_with(Vec::new);
            starts.push(StartResult {
                task_id: task.paths.task_id.clone(),
                start_id: number.clone(),
                shown_call: shown.clone(),
                visibility,
                outcome: StartOutcome::OutcomeUnknown,
                input_warning: None,
            });
            if let Err(error) = self.persist_task_locked(task, &state.metadata, &mut db) {
                if let Some(starts) = &mut state.metadata.program_door_results {
                    starts.pop();
                }
                return Err(error);
            }
            let mut child = match launch() {
                Ok(child) => child,
                Err(error) => {
                    let _ = slot.write(&shown, StartOutcome::ApprovedNotExecuted);
                    return Err(error);
                }
            };
            let record = (|| {
                let pid = child.id();
                let process = ProcessIdentity::of(pid).ok_or(io::ErrorKind::NotFound)?;
                let pgid = i32::try_from(pid).map_err(io::Error::other)?;
                let record = Record {
                    process,
                    pgid,
                    receipt: None,
                    // AFT owns the password monitor and must observe the exact
                    // setuid child, not a systemd scope launcher in its place.
                    #[cfg(target_os = "linux")]
                    unit: None,
                };
                if !verified_record(&task.paths, &number, &record) {
                    return Err(io::ErrorKind::NotFound.into());
                }
                control
                    .open_new_file(&name)?
                    .write_all(&serde_json::to_vec(&record)?)?;
                remember(&task.paths, number.clone(), record);
                Ok(())
            })();
            if let Err(error) = record {
                let _ = control.remove_file(&name);
                if child.try_wait().ok().flatten().is_some() {
                    // A very short command may finish before it can be tracked.
                    return Ok(child);
                } else {
                    // The unreaped direct child still owns this process ID.
                    unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                    std::thread::spawn(move || {
                        let pid = child.id();
                        let _ = child.wait();
                        crate::local_secret::sudo::finish_capture(pid);
                    });
                }
                let _ = slot.write(&shown, StartOutcome::Executed);
                return Err(error);
            }
            Ok(child)
        })?;
        drop(state);
        drop(db);
        let registry = self.clone();
        let task = task.clone();
        Ok((
            child,
            Box::new(move |reaped, input_warning| {
                let outcome = StartOutcome::Executed;
                let input_warning = input_warning.filter(|_| {
                    task.lock_state().is_ok_and(|state| {
                        !state.kill_in_flight
                            && !matches!(
                                state.metadata.status,
                                BgTaskStatus::Killed | BgTaskStatus::TimedOut
                            )
                    })
                });
                let _ = slot.write_with_input_warning(&shown, outcome, input_warning.clone());
                registry.save_door_result(&task, &number, outcome, input_warning);
                if reaped {
                    forget(control.path(), &number);
                    let _ = control.remove_file(&name);
                }
            }),
        ))
    }

    pub(super) fn terminate_door_starts(&self, paths: &TaskPaths, reason: &str) -> DoorStop {
        let mut result = DoorStop::default();
        let Some(starts) = live_starts().get(&paths.control_dir).cloned() else {
            return result;
        };
        for (number, record) in starts {
            if !verified_record(paths, &number, &record) {
                continue;
            }
            result.signalled = true;
            super::log_bash_kill(
                &paths.task_id,
                Some(record.process.pid),
                Some(record.pgid),
                reason,
            );
            #[cfg(target_os = "macos")]
            let ancestry = super::super::process::macos_ancestry::Ledger::capture(
                Some(record.process.clone()),
                None,
            );
            let mut evidence =
                GroupEvidence::for_program_start(record.process.clone(), record.pgid);
            #[cfg(target_os = "linux")]
            let scoped = record.unit.as_ref().and_then(|_| {
                let id = scope_id(paths, &number);
                let cgroup = super::super::task_scope::current_cgroup(record.process.pid)?;
                let name = cgroup.file_name()?.to_str()?;
                (record.unit.as_deref() == Some(name)).then_some((id, cgroup))
            });
            #[cfg(target_os = "linux")]
            let mut scope_ended = false;
            #[cfg(target_os = "linux")]
            if let Some((id, cgroup)) = scoped {
                if let Ok(Some(handle)) = self.inner.task_scopes.resolve_handle(&id, Some(&cgroup))
                {
                    let note = verified_kill::terminate_scope_or_group(
                        &handle,
                        Some(&mut evidence),
                        &mut || {},
                        || {},
                    );
                    result.warning = verified_kill::join_kill_warnings(result.warning, note);
                    let killed = self.inner.task_scopes.kill_with_audit(
                        &id,
                        Some(&cgroup),
                        Some(record.process.pid),
                        Some(record.pgid),
                        reason,
                    );
                    let confirmed = verified_kill::confirm_scope_stopped(
                        &handle,
                        Some(&evidence),
                        killed,
                        || {},
                    );
                    result.warning =
                        verified_kill::join_kill_warnings(result.warning, confirmed.err());
                    scope_ended = true;
                }
            }
            #[cfg(not(target_os = "linux"))]
            let scope_ended = false;
            if !scope_ended {
                result.warning =
                    verified_kill::join_kill_warnings(result.warning, evidence.terminate());
            }
            #[cfg(target_os = "macos")]
            ancestry.stop_escaped(record.pgid);
            if let Some(SudoRefusal::RootLeftRunning { mut pids }) =
                crate::local_secret::sudo::root_left_running(record.process.pid)
            {
                pids.retain(|pid| {
                    // SAFETY: signal zero checks permission without delivering a signal.
                    (unsafe { libc::kill(*pid as i32, 0) }) == -1
                        && io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
                });
                if !pids.is_empty() {
                    if let Some(SudoRefusal::RootLeftRunning { pids: previous }) = &mut result.root
                    {
                        previous.extend(pids);
                        previous.sort_unstable();
                        previous.dedup();
                    } else {
                        result.root = Some(SudoRefusal::RootLeftRunning { pids });
                    }
                }
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_door_results_replay_keeps_allowed_starts_when_files_are_missing_corrupt_or_unexpected(
    ) {
        use super::super::super::persistence::{allocate_task_layout, read_task_at, write_task_at};
        use crate::local_secret::program_door::results::{ResultSlot, Visibility};
        let storage = tempfile::tempdir().unwrap();
        let root = storage.path();
        let namespaced = root.join("opencode");
        let task = allocate_task_layout(&namespaced, "replayed-session").unwrap();
        let id = task.paths.task_id.clone();
        let mut metadata = PersistedTask::starting(
            id.clone(),
            "replayed-session".into(),
            "added-cli deploy".into(),
            root.into(),
            Some(root.into()),
            None,
            false,
            false,
        );
        metadata.harness = Some("opencode".into());
        let allowed = |start_id: &str, shown: &str| StartResult {
            task_id: id.clone(),
            start_id: start_id.into(),
            shown_call: shown.into(),
            outcome: StartOutcome::OutcomeUnknown,
            visibility: Visibility::OutsideSandbox,
            input_warning: None,
        };
        metadata.program_door_results = Some(vec![
            allowed("0000000000000001", "added-cli deploy"),
            allowed("0000000000000002", "added-cli missing"),
            allowed("0000000000000003", "added-cli corrupt"),
        ]);
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        write_task_at(&task, &metadata).unwrap();
        ResultSlot::new(root, &id, "0000000000000001", Visibility::OutsideSandbox)
            .unwrap()
            .write("added-cli deploy", StartOutcome::Executed)
            .unwrap();
        ResultSlot::new(root, &id, "0000000000000004", Visibility::OutsideSandbox)
            .unwrap()
            .write("added-cli forged", StartOutcome::Executed)
            .unwrap();
        let results = root.join("door-results").join(&id);
        std::fs::write(results.join("0000000000000002"), "{}").unwrap();
        std::fs::remove_file(results.join("0000000000000002")).unwrap();
        std::fs::write(results.join("0000000000000003"), "{").unwrap();

        let registry = BgTaskRegistry::default();
        registry
            .rehydrate_resolved_task(metadata, task.paths.clone(), "replayed-session")
            .unwrap();
        let records = read_task_at(&task).unwrap().program_door_results.unwrap();
        assert_eq!(records.len(), 3);
        assert_eq!(
            records[0].reply_line().as_deref(),
            Some("Ran outside the sandbox: `added-cli deploy`.")
        );
        for (record, label) in records[1..].iter().zip(["missing", "corrupt"]) {
            assert_eq!(record.reply_line().unwrap(), format!("AFT lost contact with `added-cli {label}`. Its result isn't known, and it may still run."));
        }

        let mut looped = read_task_at(&task).unwrap();
        let again = StartResult {
            start_id: "0000000000000005".into(),
            ..records[0].clone()
        };
        looped.program_door_results = Some(vec![records[0].clone(), again]);
        assert_eq!(
            rendered_door_results(&looped, None).as_deref(),
            Some("Ran outside the sandbox: `added-cli deploy`."),
            "equal calls of a loop are named once"
        );

        let kept = ResultSlot::new(
            root,
            "bash-ffffffffffffffff",
            "0000000000000001",
            Visibility::Open,
        );
        kept.unwrap()
            .write("other", StartOutcome::Executed)
            .unwrap();
        super::super::super::persistence::delete_resolved_task(&task).unwrap();
        assert!(!results.exists(), "the results go with their task");
        assert!(root
            .join("door-results/bash-ffffffffffffffff/0000000000000001")
            .exists());
    }

    #[test]
    fn program_door_recovery_rejects_forged_ownership_and_stop_uses_memory() {
        use super::super::super::persistence::{
            allocate_task_layout, write_task_at, PersistedTask,
        };
        let storage = tempfile::tempdir().unwrap();
        let task = allocate_task_layout(storage.path(), "session").unwrap();
        let mut metadata = PersistedTask::starting(
            task.paths.task_id.clone(),
            "session".into(),
            "sleep 30".into(),
            storage.path().to_owned(),
            None,
            None,
            false,
            false,
        );
        metadata.launch_owner = Some(ProcessIdentity::from_epoch(std::process::id(), 1));
        write_task_at(&task, &metadata).unwrap();
        let spawn = || {
            let mut command = Command::new("/bin/sleep");
            command.arg("30");
            aft_base::process::start_new_session(&mut command);
            command.spawn().unwrap()
        };
        let mut child = spawn();
        let birth = ProcessIdentity::of(child.id()).unwrap();
        let pgid = child.id() as i32;
        let valid = Record {
            process: birth.clone(),
            pgid,
            receipt: None,
            #[cfg(target_os = "linux")]
            unit: None,
        };
        let wrong_birth = Record {
            process: ProcessIdentity::from_epoch(
                birth.pid,
                birth.started_at_ms.saturating_sub(100_000),
            ),
            ..valid.clone()
        };
        let own_group = Record {
            process: ProcessIdentity::of(std::process::id()).unwrap(),
            // SAFETY: this reads the group of the test process without signalling it.
            pgid: unsafe { libc::getpgrp() },
            receipt: None,
            ..valid.clone()
        };
        let write = |number: &str, record: &Record| {
            let name = format!("{PREFIX}{number}");
            super::super::super::persistence::randomized_atomic_replace(
                &task.dirs.control,
                std::ffi::OsStr::new(&name),
                &serde_json::to_vec(record).unwrap(),
            )
            .unwrap();
        };
        write("0000000000000001", &wrong_birth);
        write("0000000000000002", &own_group);
        #[cfg(target_os = "linux")]
        write(
            "0000000000000003",
            &Record {
                unit: Some("foreign.service".into()),
                ..valid.clone()
            },
        );
        recover_door_starts(&metadata, &task.paths);
        assert!(!has_door_records(&task.paths));
        let registry = BgTaskRegistry::default();
        assert!(
            !registry
                .terminate_door_starts(&task.paths, "test")
                .signalled
        );
        assert!(child.try_wait().unwrap().is_none());
        write("0000000000000001", &valid);
        recover_door_starts(&metadata, &task.paths);
        assert!(has_door_records(&task.paths));
        let mut unrelated = spawn();
        write(
            "0000000000000001",
            &Record {
                process: ProcessIdentity::of(unrelated.id()).unwrap(),
                pgid: unrelated.id() as i32,
                receipt: None,
                #[cfg(target_os = "linux")]
                unit: None,
            },
        );
        recover_door_starts(&metadata, &task.paths);
        assert!(
            registry
                .terminate_door_starts(&task.paths, "test")
                .signalled
        );
        assert!(!child.wait().unwrap().success());
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().unwrap();
        let _ = unrelated.wait();
        forget(&task.paths.control_dir, "0000000000000001");
    }
}

pub(super) fn has_door_records(paths: &TaskPaths) -> bool {
    live_starts().contains_key(&paths.control_dir)
}

#[derive(Default)]
pub(super) struct DoorStop {
    pub(super) signalled: bool,
    pub(super) warning: Option<String>,
    pub(super) root: Option<SudoRefusal>,
}

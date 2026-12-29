use super::super::persistence::{read_exit_marker, resolve_task_layout, TaskLayout, TaskPaths};
use super::verified_kill::{self, GroupEvidence};
use super::{BgTask, BgTaskRegistry, BgTaskStatus};
use crate::local_secret::helper::Connection;
use crate::local_secret::program_door::{OmittedNames, PreparedStart, SUPERVISOR_ARG};
use crate::local_secret::refusal::SudoRefusal;
use aft_base::pinned_dir::PinnedDir;
use aft_base::process_identity::ProcessIdentity;
use serde::{Deserialize, Serialize};
use std::io::{self, Write};
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::process::Command;

const PREFIX: &str = "door-start-";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    process: ProcessIdentity,
    pgid: i32,
    #[cfg(target_os = "linux")]
    scope: Option<Scope>,
}

#[cfg(target_os = "linux")]
#[derive(Serialize, Deserialize)]
struct Scope {
    id: String,
    unit: String,
    cgroup: PathBuf,
}

fn control(paths: &TaskPaths) -> io::Result<std::sync::Arc<PinnedDir>> {
    let task = resolve_task_layout(&paths.session_dir, &paths.task_id)?;
    if task.paths.layout != TaskLayout::Directory || task.paths.control_dir != paths.control_dir {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(task.dirs.control)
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
        if !has_door_records(&task.paths) {
            return;
        }
        let has_exit_marker = read_exit_marker(&task.paths).is_ok_and(|marker| marker.is_some());
        if terminal_only && !record.terminal && !has_exit_marker {
            return;
        }
        let Ok(metadata) = super::super::persistence::reread_storage_task_record(record) else {
            return;
        };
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
        task: &BgTask,
        start: PreparedStart,
        connection: &Connection,
        omitted: &OmittedNames,
    ) -> io::Result<()> {
        let control = control(&task.paths)?;
        let mut random = [0; 8];
        getrandom::fill(&mut random).map_err(|error| io::Error::other(error.to_string()))?;
        let number = format!("{:016x}", u64::from_ne_bytes(random));
        let name = std::ffi::OsString::from(format!("{PREFIX}{number}"));
        let program = start.program().to_owned();
        let omitted_names = start.omitted().to_vec();
        let executable = crate::pinned_executable::path()?;
        let args = [std::ffi::OsString::from(SUPERVISOR_ARG)];
        #[cfg(target_os = "linux")]
        let scope_id = format!("{}-door-{number}", task.task_id);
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
            scope.argv(&executable, &args)
        } else {
            (executable, args.to_vec())
        };
        let mut command = Command::new(executable);
        command.args(args);
        let mut staged = start.stage(connection, command)?;
        let process = ProcessIdentity::of(staged.pid).ok_or(io::ErrorKind::NotFound)?;
        let pgid = i32::try_from(staged.pid).map_err(io::Error::other)?;
        if !super::super::process::is_running_in_group(&process, pgid) {
            return Err(io::ErrorKind::NotFound.into());
        }
        let record = Record {
            process,
            pgid,
            #[cfg(target_os = "linux")]
            scope: scope_launch
                .as_ref()
                .map(|scope| {
                    let handle = scope
                        .await_placement(staged.pid, std::time::Duration::from_secs(1))
                        .map_err(io::Error::other)?;
                    Ok::<_, io::Error>(Scope {
                        unit: super::super::task_scope::scope_unit(&scope_id)?,
                        id: scope_id.clone(),
                        cgroup: handle.cgroup().to_owned(),
                    })
                })
                .transpose()?,
        };
        {
            // Stop publishes Killing under this lock before inspecting the
            // records. The exit marker catches a shell the watchdog hasn't reaped.
            let state = task.lock_state().map_err(|_| io::ErrorKind::Other)?;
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
                    staged.release(omitted.notices(&program, &omitted_names))
                })();
                if write.is_err() {
                    let _ = control.remove_file(&name);
                }
                write
            })?;
        }
        staged.reap(move |settled| {
            // An unexpectedly killed supervisor may have left processes; keep
            // their record for cleanup. An ordinary end must not kill its daemons.
            if settled {
                let _ = control.remove_file(&name);
            }
        });
        Ok(())
    }

    pub(super) fn terminate_door_starts(&self, paths: &TaskPaths, reason: &str) -> DoorStop {
        let mut result = DoorStop::default();
        let Ok(control) = control(paths) else {
            return result;
        };
        let Ok(entries) = control.unix_entries() else {
            return result;
        };
        for (name, _) in entries.flatten() {
            let Some(number) = name.to_str().and_then(|name| name.strip_prefix(PREFIX)) else {
                continue;
            };
            if number.len() != 16 || !number.bytes().all(|byte| byte.is_ascii_hexdigit()) {
                continue;
            }
            let Ok(file) = control.open_file(&name, false) else {
                continue;
            };
            if !file.metadata().is_ok_and(|metadata| metadata.len() < 8192) {
                continue;
            }
            let Ok(record) = serde_json::from_reader::<_, Record>(file) else {
                continue;
            };
            if record.pgid <= 0
                || u32::try_from(record.pgid) != Ok(record.process.pid)
                || !super::super::process::is_running_in_group(&record.process, record.pgid)
            {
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
            let scoped = record.scope.filter(|scope| {
                scope.id == format!("{}-door-{number}", paths.task_id)
                    && super::super::task_scope::scope_unit(&scope.id)
                        .is_ok_and(|unit| unit == scope.unit)
                    && super::super::task_scope::process_in_task_scope(
                        &scope.id,
                        record.process.pid,
                    )
            });
            #[cfg(target_os = "linux")]
            let mut scope_ended = false;
            #[cfg(target_os = "linux")]
            if let Some(scope) = scoped {
                if let Ok(Some(handle)) = self
                    .inner
                    .task_scopes
                    .resolve_handle(&scope.id, Some(&scope.cgroup))
                {
                    let note = verified_kill::terminate_scope_or_group(
                        &handle,
                        Some(&mut evidence),
                        &mut || {},
                        || {},
                    );
                    result.warning = verified_kill::join_kill_warnings(result.warning, note);
                    let killed = self.inner.task_scopes.kill_with_audit(
                        &scope.id,
                        Some(&scope.cgroup),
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
    fn program_door_stop_checks_the_recorded_process_birth() {
        use super::super::super::persistence::{
            allocate_task_layout, write_task_at, PersistedTask,
        };
        let storage = tempfile::tempdir().unwrap();
        let task = allocate_task_layout(storage.path(), "session").unwrap();
        let metadata = PersistedTask::starting(
            task.paths.task_id.clone(),
            "session".into(),
            "sleep 30".into(),
            storage.path().to_owned(),
            None,
            None,
            false,
            false,
        );
        write_task_at(&task, &metadata).unwrap();
        let record_name = std::ffi::OsStr::new("door-start-0000000000000001");
        let mut command = Command::new("/bin/sleep");
        command.arg("30");
        aft_base::process::start_new_session(&mut command);
        let mut child = command.spawn().unwrap();
        let birth = ProcessIdentity::of(child.id()).unwrap();
        let pgid = child.id() as i32;
        let wrong = Record {
            process: ProcessIdentity::from_epoch(
                birth.pid,
                birth.started_at_ms.saturating_sub(100_000),
            ),
            pgid,
            #[cfg(target_os = "linux")]
            scope: None,
        };
        let write = |record| {
            super::super::super::persistence::randomized_atomic_replace(
                &task.dirs.control,
                record_name,
                &serde_json::to_vec(&record).unwrap(),
            )
            .unwrap();
        };
        write(wrong);
        let registry = BgTaskRegistry::default();
        assert!(
            !registry
                .terminate_door_starts(&task.paths, "test")
                .signalled
        );
        assert!(child.try_wait().unwrap().is_none());
        write(Record {
            process: birth,
            pgid,
            #[cfg(target_os = "linux")]
            scope: None,
        });
        assert!(
            registry
                .terminate_door_starts(&task.paths, "test")
                .signalled
        );
        assert!(!child.wait().unwrap().success());
    }
}

pub(super) fn has_door_records(paths: &TaskPaths) -> bool {
    control(paths)
        .and_then(|dir| dir.unix_entries())
        .is_ok_and(|mut entries| {
            entries.any(|entry| {
                entry.is_ok_and(|(name, _)| {
                    name.to_str().is_some_and(|name| name.starts_with(PREFIX))
                })
            })
        })
}

#[derive(Default)]
pub(super) struct DoorStop {
    pub(super) signalled: bool,
    pub(super) warning: Option<String>,
    pub(super) root: Option<SudoRefusal>,
}

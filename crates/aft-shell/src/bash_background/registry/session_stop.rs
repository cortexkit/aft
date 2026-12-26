use super::saved_task_scan::saved_storage_dirs;
use super::*;
use crate::bash_background::TaskIdentity;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SessionStopKind {
    Shell,
    Pty,
    RemoteBuild,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SessionStopOutcome {
    Stopped,
    AlreadyFinished,
    Unconfirmed,
}

pub struct SessionStopEntry {
    pub id: String,
    pub kind: SessionStopKind,
    pub description: Option<String>,
    pub local_fate_unknown: bool,
}

impl SessionStopEntry {
    pub(super) fn for_task(
        metadata: &PersistedTask,
        secrets: Option<&crate::log_redact::SecretValues>,
    ) -> Self {
        let kind = if metadata.remote.is_some() {
            SessionStopKind::RemoteBuild
        } else if metadata.mode == BgMode::Pty {
            SessionStopKind::Pty
        } else {
            SessionStopKind::Shell
        };
        let command = metadata.command.trim();
        let description = metadata
            .shell_call
            .as_ref()
            .and_then(|shell| shell.description.as_deref())
            .map(str::trim)
            .filter(|text| !text.is_empty() && (command.is_empty() || !text.contains(command)))
            .and_then(|text| {
                if secrets.is_none() && !metadata.has_safe_completion_redaction_after_restart() {
                    return None;
                }
                let text = crate::log_redact::redact_command(text);
                let text = crate::log_redact::redact_ticket_digest(
                    &text,
                    metadata.completion_ticket_digest.as_deref(),
                )
                .ok()?;
                Some(if let Some(secrets) = secrets {
                    secrets.redact(&text).into_owned()
                } else {
                    text.into_owned()
                })
            });
        Self {
            id: metadata.task_id.clone(),
            kind,
            description,
            local_fate_unknown: local_fate_unknown(metadata),
        }
    }
}

/// A task selected by the principal, harness and session recorded at launch.
pub struct SessionStopTask {
    registry: BgTaskRegistry,
    /// `None` for a task held as a compact entry, which has nothing to stop.
    task: Option<Arc<BgTask>>,
    owner: TaskIdentity,
    already_finished: bool,
    pub display: SessionStopEntry,
}

impl SessionStopTask {
    pub fn stop(self) -> SessionStopOutcome {
        self.stop_with_remote_claim(false).0
    }

    /// Stop the task. A command that stopped comes with the line that says so
    /// if AFT could not confirm the end of every process it started.
    pub fn stop_with_remote_claim(
        self,
        preclaimed: bool,
    ) -> (SessionStopOutcome, Option<&'static str>) {
        let mut warning = None;
        let outcome = self.stop_noting_cleanup(preclaimed, &mut warning);
        (
            outcome,
            warning.filter(|_| outcome == SessionStopOutcome::Stopped),
        )
    }

    fn stop_noting_cleanup(
        self,
        preclaimed: bool,
        warning: &mut Option<&'static str>,
    ) -> SessionStopOutcome {
        use SessionStopOutcome::*;
        let Some(task) = self.task.clone() else {
            return AlreadyFinished;
        };
        if task
            .lock_state()
            .is_ok_and(|state| local_fate_unknown(&state.metadata))
        {
            return Unconfirmed;
        }
        if self.already_finished && !preclaimed {
            return AlreadyFinished;
        }
        let _owner = crate::bash_background::task_identity_scope(Some(self.owner.clone()));
        let owns_remote_cancel = preclaimed || self.claim_remote_cancel(&task);
        let killed = self.registry.kill(&task.task_id, &task.session_id);
        match killed {
            Ok(snapshot) => {
                *warning = snapshot.timeout_cleanup_warning();
                if self.display.kind == SessionStopKind::RemoteBuild {
                    if let Some(proof) = snapshot.stop_evidence {
                        return proof;
                    }
                }
                if self.display.kind == SessionStopKind::RemoteBuild
                    && task.lock_state().is_ok_and(|state| {
                        state
                            .metadata
                            .remote
                            .as_ref()
                            .is_some_and(|remote| remote.cancel_pending)
                    })
                {
                    return Unconfirmed;
                }
                if snapshot.info.status == BgTaskStatus::FateUnknown
                    || snapshot.live_descendants_omitted > 0
                    || snapshot
                        .live_descendants
                        .as_ref()
                        .is_some_and(|members| !members.is_empty())
                {
                    Unconfirmed
                } else if snapshot.stop_evidence == Some(Stopped)
                    || snapshot.kill_signaled
                    || owns_remote_cancel && snapshot.info.status == BgTaskStatus::Killed
                {
                    Stopped
                } else if snapshot.info.status.is_terminal() {
                    AlreadyFinished
                } else {
                    Unconfirmed
                }
            }
            Err(error) => {
                log::debug!("session stop task {}: {error}", task.task_id);
                Unconfirmed
            }
        }
    }

    fn claim_remote_cancel(&self, task: &Arc<BgTask>) -> bool {
        if self.display.kind == SessionStopKind::RemoteBuild {
            // Save the owed cancel before the runner confirms it, so a new
            // AFT process can retry even if the project never opens again.
            return match self.registry.claim_session_stop_cancel(task) {
                Ok(first) => first,
                Err(error) => {
                    log::warn!(
                        "session stop could not record remote cancel for {}: {error}",
                        task.task_id
                    );
                    false
                }
            };
        }
        false
    }
}

/// The remote cancellation outcome `bash.kill_scope` reports for a stopped
/// task, or `None` for a local one.
pub(super) fn scope_remote_cancel(task: &BgTask) -> Option<ScopeRemoteCancel> {
    task.lock_state().ok().and_then(|state| {
        state
            .metadata
            .remote
            .as_ref()
            .map(|remote| ScopeRemoteCancel {
                job_id: remote.job_id.map(|id| id.to_string()),
                cancel: remote
                    .owner_pause_cancel
                    .clone()
                    .unwrap_or_else(|| "failed: cancellation outcome unavailable".into()),
            })
    })
}

fn owns(metadata: &PersistedTask, owner: &TaskIdentity, raw_harness: &str) -> bool {
    metadata.launching_identity.as_ref() == Some(owner)
        && metadata.session_id == owner.session
        && metadata
            .launching_raw_harness
            .as_deref()
            .unwrap_or(&owner.harness)
            == raw_harness
}

fn possibly_running(metadata: &PersistedTask) -> bool {
    !metadata.is_terminal()
        || metadata.live_descendants_omitted > 0
        || metadata
            .live_descendants
            .as_ref()
            .is_some_and(|members| !members.is_empty())
        || metadata.status == BgTaskStatus::FateUnknown
}

fn local_fate_unknown(metadata: &PersistedTask) -> bool {
    metadata.status == BgTaskStatus::FateUnknown && metadata.remote.is_none()
}

impl BgTaskRegistry {
    pub fn session_stop_tasks(
        &self,
        owner: &TaskIdentity,
        raw_harness: &str,
        cutoff: u64,
    ) -> Vec<SessionStopTask> {
        let compacted = self
            .compact_tasks_where(|entry| {
                entry.origin.launching_identity.as_ref() == Some(owner)
                    && entry.origin.session_id == owner.session
                    && entry
                        .origin
                        .raw_harness
                        .as_deref()
                        .unwrap_or(&owner.harness)
                        == raw_harness
                    && entry.started_at <= cutoff
            })
            .into_iter()
            .map(|entry| SessionStopTask {
                registry: self.clone(),
                task: None,
                owner: owner.clone(),
                already_finished: true,
                display: entry.stop_entry(),
            });
        self.task_arcs()
            .into_iter()
            .filter_map(|task| {
                if task.launching_identity.as_ref() != Some(owner) {
                    return None;
                }
                let state = task.lock_state().ok()?;
                let metadata = &state.metadata;
                if !owns(metadata, owner, raw_harness) || metadata.started_at > cutoff {
                    return None;
                }
                let secrets = task.completion_secrets.try_lock().ok();
                let display = SessionStopEntry::for_task(
                    metadata,
                    secrets.as_deref().and_then(Option::as_ref),
                );
                let already_finished = !possibly_running(metadata);
                drop(secrets);
                drop(state);
                Some(SessionStopTask {
                    registry: self.clone(),
                    task: Some(task),
                    owner: owner.clone(),
                    already_finished,
                    display,
                })
            })
            .chain(compacted)
            .collect()
    }

    /// Recover only saved work owned by this exact session. Remote workers
    /// resume only after the cancel intent is saved, so recovery cannot submit
    /// another job or start a local fallback on behalf of this stop request.
    pub fn recover_saved_session_tasks(
        storage_root: &Path,
        owner: &TaskIdentity,
        raw_harness: &str,
        cutoff: u64,
        live: &[BgTaskRegistry],
    ) -> (
        Vec<BgTaskRegistry>,
        Vec<(SessionStopEntry, String)>,
        Vec<SessionStopEntry>,
        HashSet<String>,
    ) {
        let _owner = crate::bash_background::task_identity_scope(Some(owner.clone()));
        let mut uncertain = Vec::new();
        let (recovered, errors) = Self::recover_saved_stop_tasks(
            storage_root,
            saved_storage_dirs(storage_root).0,
            live,
            |dir| {
                saved_task_records([session_tasks_dir(dir, &owner.session)], |metadata| {
                    owns(metadata, owner, raw_harness)
                        && metadata.started_at <= cutoff
                        && possibly_running(metadata)
                })
            },
            |metadata| {
                if !local_fate_unknown(metadata) {
                    return false;
                }
                // A saved unknown fate is reportable without adopting or trying
                // to signal any process from the record.
                uncertain.push(SessionStopEntry::for_task(metadata, None));
                true
            },
        );
        #[allow(unused_mut)]
        let mut claimed = HashSet::new();
        for registry in &recovered {
            for task in registry.task_arcs() {
                match registry.claim_session_stop_cancel(&task) {
                    Ok(true) => {
                        claimed.insert(task.task_id.clone());
                    }
                    Err(error) => log::warn!("saved session task {}: {error}", task.task_id),
                    Ok(false) => {}
                };
            }
            registry.start_held_remote_workers();
        }
        (recovered, errors, uncertain, claimed)
    }

    pub(super) fn recover_saved_stop_tasks(
        storage_root: &Path,
        storage_dirs: Vec<PathBuf>,
        live: &[BgTaskRegistry],
        mut select: impl FnMut(&Path) -> Vec<PersistedTask>,
        mut report_only: impl FnMut(&PersistedTask) -> bool,
    ) -> (Vec<BgTaskRegistry>, Vec<(SessionStopEntry, String)>) {
        let mut recovered = Vec::new();
        let mut errors = Vec::new();
        for storage_dir in storage_dirs {
            let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
            // Revoke speech tickets in the storage root's aft.db, not a harness subdirectory.
            let speech_db = storage_root.join("aft.db");
            if speech_db.is_file() {
                *registry
                    .inner
                    .speech_db_path
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(speech_db);
            }
            registry
                .inner
                .saved_task_recovery
                .store(true, Ordering::Release);
            *registry
                .inner
                .held_remote_workers
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(Vec::new());
            for metadata in select(&storage_dir) {
                if live
                    .iter()
                    .chain(&recovered)
                    .any(|other| other.holds_registered_task(&metadata.task_id))
                {
                    continue;
                }
                if report_only(&metadata) {
                    continue;
                }
                if let Err(error) = registry.recover_watch_task(
                    &storage_dir,
                    &metadata.session_id,
                    &metadata.task_id,
                    metadata.project_root.as_deref(),
                    metadata.harness.as_deref(),
                ) {
                    errors.push((SessionStopEntry::for_task(&metadata, None), error));
                }
            }
            if registry.task_arcs().is_empty() {
                registry.detach();
            } else {
                recovered.push(registry);
            }
        }
        (recovered, errors)
    }
}

fn saved_task_records(
    sessions: impl IntoIterator<Item = PathBuf>,
    select: impl Fn(&PersistedTask) -> bool,
) -> Vec<PersistedTask> {
    let mut records = Vec::new();
    for session_dir in sessions {
        let Ok((task_ids, _invalid)) = discover_task_ids(&session_dir) else {
            continue;
        };
        for task_id in task_ids {
            let Ok(metadata) =
                resolve_task_layout(&session_dir, &task_id).and_then(|task| read_task_at(&task))
            else {
                continue;
            };
            if metadata.task_id == task_id && select(&metadata) {
                records.push(metadata);
            }
        }
    }
    records
}

#[cfg(test)]
mod tests {
    use super::*;

    fn owner() -> TaskIdentity {
        TaskIdentity {
            principal: Some("direct".into()),
            harness: "runner".into(),
            session: "session".into(),
        }
    }

    fn local_task(
        registry: &BgTaskRegistry,
        dir: &tempfile::TempDir,
        harness: &str,
        status: BgTaskStatus,
    ) -> String {
        let _owner = crate::bash_background::task_identity_scope(Some(owner()));
        let (id, task) = super::super::test_support::insert_terminal_piped_task(
            registry, dir, "true", "", "", false,
        );
        let mut state = task.lock_state().unwrap();
        state.metadata.launching_raw_harness = Some(harness.into());
        state.metadata.mark_terminal(status, None, None);
        crate::bash_background::persistence::write_task(&task.paths.json, &state.metadata).unwrap();
        id
    }

    #[test]
    fn stop_session_local_unknown_live_keeps_uncertainty() {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
        let id = local_task(&registry, &dir, "runner", BgTaskStatus::FateUnknown);
        let task = registry
            .session_stop_tasks(&owner(), "runner", u64::MAX)
            .pop()
            .expect("include the unknown task");
        assert_eq!(task.display.id, id);
        assert!(matches!(task.stop(), SessionStopOutcome::Unconfirmed));
    }

    #[test]
    fn stop_session_local_unknown_saved_keeps_uncertainty() {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
        let id = local_task(&registry, &dir, "runner", BgTaskStatus::FateUnknown);
        registry.detach();
        let (recovered, errors, uncertain, _) = BgTaskRegistry::recover_saved_session_tasks(
            dir.path(),
            &owner(),
            "runner",
            u64::MAX,
            &[],
        );
        assert!(errors.is_empty());
        assert!(
            recovered.is_empty(),
            "don't adopt a process of unknown fate"
        );
        assert_eq!(uncertain.len(), 1);
        assert_eq!(uncertain[0].id, id);
    }

    #[test]
    fn stop_session_same_principal_and_session_keep_raw_harnesses_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
        let runner = local_task(&registry, &dir, "runner", BgTaskStatus::Completed);
        let broca = local_task(&registry, &dir, "broca", BgTaskStatus::Completed);
        for (harness, id) in [("runner", runner), ("broca", broca)] {
            let tasks = registry.session_stop_tasks(&owner(), harness, u64::MAX);
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].display.id, id);
        }
    }

    #[test]
    fn stop_session_does_not_claim_a_concurrently_killed_local_task() {
        let dir = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::new(Arc::new(Mutex::new(None)));
        let id = local_task(&registry, &dir, "runner", BgTaskStatus::Running);
        let selected = registry
            .session_stop_tasks(&owner(), "runner", u64::MAX)
            .pop()
            .unwrap();
        let local = registry.task(&id).unwrap();
        local
            .lock_state()
            .unwrap()
            .metadata
            .mark_terminal(BgTaskStatus::Killed, None, None);
        assert_eq!(selected.stop(), SessionStopOutcome::AlreadyFinished);
    }

    #[tokio::test]
    async fn stop_session_uses_remote_proof_for_a_task_of_unknown_fate() {
        use crate::exec_remote::types::{Outcome, TerminalRecord};
        use crate::exec_remote::wire_fixture::{daemon, id, Script};
        use remote::fixture::{
            cancel_requests, cancel_unknown_terminal, finished_remote_for_cancel,
        };

        for (script, stopped) in [
            (Script::Cancel, true),
            (
                Script::CancelTerminal {
                    terminal: || TerminalRecord::new(id(), Outcome::Exit { code: 0 }, 1, 0, 0),
                    stderr: "",
                },
                false,
            ),
        ] {
            let daemon = daemon(script, "exec-remote/v1").await;
            let dir = tempfile::tempdir().unwrap();
            let (registry, task_id, _) = {
                let _owner = crate::bash_background::task_identity_scope(Some(owner()));
                finished_remote_for_cancel(
                    dir.path(),
                    daemon.connection.clone(),
                    cancel_unknown_terminal(),
                )
            };
            let task = registry
                .session_stop_tasks(&owner(), "runner", u64::MAX)
                .pop()
                .expect("owned remote task");
            assert_eq!(task.display.id, task_id);
            let outcome = tokio::task::spawn_blocking(move || task.stop())
                .await
                .unwrap();
            assert_eq!(cancel_requests(&daemon).len(), 1);
            if stopped {
                assert!(
                    matches!(outcome, SessionStopOutcome::Stopped),
                    "runner proved cancellation"
                );
            } else {
                assert!(
                    matches!(outcome, SessionStopOutcome::AlreadyFinished),
                    "runner proved natural exit"
                );
            }
        }
    }
}

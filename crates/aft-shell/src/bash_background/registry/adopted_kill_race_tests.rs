//! After a restart, two registries in one process can hold the same saved
//! command: a session stop recovers it into a private registry and kills it,
//! while startup recovery (or a project bind) adopts it for its project. The
//! command dies at the kill's first signal, some time before the kill writes
//! its exit marker. A holder that observes the command in that gap must not
//! record its outcome as unknown after the stop has reported it stopped.
//!
//! Each test pauses the stop's kill right after its signal, with a gate, so
//! the other holder looks at the command exactly in that gap.

use super::test_support::without_named_task_scope;
use super::*;
use crate::bash_background::persistence::{create_task_layout, read_task, write_task};
use crate::bash_background::TaskIdentity;

const SESSION: &str = "session";
const HARNESS: &str = "runner";

fn owner() -> TaskIdentity {
    TaskIdentity {
        principal: Some("direct".into()),
        harness: HARNESS.into(),
        session: SESSION.into(),
    }
}

/// A command a previous AFT process started, still running in its own
/// process group, and its saved record. The test reaps the command as soon as
/// it exits, the way init reaps an orphan, so it never lingers as a zombie.
struct SavedCommand {
    id: String,
    pid: u32,
    paths: TaskPaths,
    exited: crossbeam_channel::Receiver<()>,
}

impl SavedCommand {
    fn start(storage: &Path, id: &str) -> Self {
        let mut command = std::process::Command::new("sleep");
        command.arg("30");
        // AFT starts detached commands in a fresh OS session. A process group
        // alone can inherit a session outside the runner's PID namespace. With
        // that session ID hidden, recovery cannot verify the command's leader.
        crate::bash_background::process::start_new_session(&mut command);
        let mut child = command.spawn().unwrap();
        let pid = child.id();
        let (exited_tx, exited) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let _ = child.wait();
            let _ = exited_tx.send(());
        });
        let layout = create_task_layout(storage, SESSION, id).unwrap();
        drop(TaskIoHandles::create(&layout, BgMode::Pipes, false).unwrap());
        let mut metadata = PersistedTask::starting(
            id.to_string(),
            SESSION.to_string(),
            "sleep 30".to_string(),
            storage.to_path_buf(),
            Some(storage.to_path_buf()),
            Some(30_000),
            true,
            false,
        );
        metadata.mark_running(pid, pid as i32);
        // Recorded after the process started, so its ids name this command.
        metadata.started_at = unix_millis();
        metadata.launching_identity = Some(owner());
        metadata.launching_raw_harness = Some(HARNESS.into());
        write_task(&layout.paths.json, &metadata).unwrap();
        Self {
            id: id.to_string(),
            pid,
            paths: layout.paths,
            exited,
        }
    }
}

impl Drop for SavedCommand {
    fn drop(&mut self) {
        // Only a command that has not been reaped still owns its group id.
        if matches!(
            self.exited.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        ) {
            unsafe {
                libc::killpg(self.pid as i32, libc::SIGKILL);
            }
        }
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn saved_sign_in_fixture(storage: &Path) -> (SavedCommand, std::fs::File, PathBuf) {
    use crate::bash_background::secret_handover::{prepare_root, Authority};
    use crate::bash_background::secret_restart::Helpers;
    use std::os::fd::AsRawFd;
    // Different temporary storage roots do not isolate the process's task
    // write fences, which identify a task by its session and task id.
    let command = SavedCommand::start(storage, &random_slug());
    assert_eq!(
        unsafe { libc::getsid(command.pid as i32) },
        command.pid as i32
    );
    let mut metadata = read_task(&command.paths.json).unwrap();
    metadata.secret_helpers = Some(Helpers::SignIns);
    metadata.detached_output = true;
    metadata.secret_continuity = Some(Authority {
        authorization: serde_json::from_value(serde_json::json!({
            "owner": {"kind": "reserved", "module_id": "aft"},
            "ref": "fixture", "scope_epoch": 1, "kind": "head", "owner_authorized": true
        }))
        .unwrap(),
        labels: Vec::new(),
        forbidden_loopback_ports: Vec::new(),
    });
    write_task(&command.paths.json, &metadata).unwrap();
    let (lock, _) = crate::bash_background::detached_output::create(&command.paths).unwrap();
    assert_eq!(
        unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) },
        0
    );
    let record = prepare_root(storage).unwrap().join(&command.id);
    std::fs::create_dir(&record).unwrap();
    std::fs::write(record.join("owner"), b"not read by saved task stop").unwrap();
    (command, lock, record)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn sign_in_recovery_stop_signals_the_reader_without_waiting_for_a_database() {
    let storage = tempfile::tempdir().unwrap();
    let (command, lock, record) = saved_sign_in_fixture(storage.path());
    let start = Instant::now();
    let (recovered, errors, uncertain, _) = without_named_task_scope(|| {
        BgTaskRegistry::recover_saved_session_tasks(
            storage.path(),
            &owner(),
            HARNESS,
            u64::MAX,
            &[],
        )
    });
    assert!(start.elapsed() < Duration::from_secs(3));
    assert!(errors.is_empty() && uncertain.is_empty());
    assert!(record.join("retire").is_file());
    let task = recovered
        .iter()
        .flat_map(|registry| registry.session_stop_tasks(&owner(), HARNESS, u64::MAX))
        .next()
        .unwrap();
    let _ = without_named_task_scope(move || task.stop());
    command.exited.recv_timeout(Duration::from_secs(3)).unwrap();
    drop(lock);
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn sign_in_recovery_shutdown_leaves_the_offer_and_saves_no_loss() {
    let storage = tempfile::tempdir().unwrap();
    let (command, _lock, record) = saved_sign_in_fixture(storage.path());
    let registry = BgTaskRegistry::default();
    let (waiting, arrived) = crossbeam_channel::bounded(1);
    let worker = {
        let registry = registry.clone();
        let id = command.id.clone();
        let storage = storage.path().to_owned();
        std::thread::spawn(move || {
            super::secret_custody::SECRET_DATABASE_WAIT.set(Some(waiting));
            crate::sandbox_spawn::sign_in_floor::with_eligible_host_for_test(|| {
                without_named_task_scope(|| {
                    registry.recover_watch_task(&storage, SESSION, &id, None, None)
                })
                .unwrap();
            })
        })
    };
    arrived
        .recv_timeout(Duration::from_secs(5))
        .expect("the recovery must wait on its unavailable database");
    registry.detach();
    worker.join().unwrap();
    assert!(!record.join("retract").exists());
    assert!(!record.join("retire").exists());
    assert!(read_task(&command.paths.json)
        .unwrap()
        .secret_helpers_lost_at
        .is_none());
}

/// Runs the session stop's saved-task path on its own thread: recover the
/// command into a private registry and stop it. `live` is empty, as when the
/// stop looked at the live registries before startup recovery adopted it.
fn stop_saved_session(
    storage: &Path,
) -> std::thread::JoinHandle<(SessionStopOutcome, Vec<BgTaskRegistry>)> {
    let storage = storage.to_path_buf();
    std::thread::spawn(move || {
        without_named_task_scope(|| {
            let (recovered, errors, uncertain, _) = BgTaskRegistry::recover_saved_session_tasks(
                &storage,
                &owner(),
                HARNESS,
                u64::MAX,
                &[],
            );
            assert!(errors.is_empty() && uncertain.is_empty());
            let task = recovered
                .iter()
                .flat_map(|registry| registry.session_stop_tasks(&owner(), HARNESS, u64::MAX))
                .next()
                .expect("the stop recovers the saved command");
            (task.stop(), recovered)
        })
    })
}

fn wait_until_terminal(registry: &BgTaskRegistry, task: &Arc<BgTask>) -> BgTaskStatus {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let _ = registry.poll_task(task);
        let status = task.lock_state().unwrap().metadata.status.clone();
        if status.is_terminal() || Instant::now() >= deadline {
            return status;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn finish_stop(
    release: crossbeam_channel::Sender<()>,
    stop: std::thread::JoinHandle<(SessionStopOutcome, Vec<BgTaskRegistry>)>,
) {
    release.send(()).unwrap();
    let (outcome, recovered) = stop.join().unwrap();
    for registry in recovered {
        registry.detach();
    }
    assert_eq!(outcome, SessionStopOutcome::Stopped);
}

#[test]
fn replay_waits_for_another_registrys_kill_of_the_same_saved_command() {
    let storage = tempfile::tempdir().unwrap();
    let command = SavedCommand::start(storage.path(), "bash-00000000000000c1");
    let (signalled, release) =
        install_kill_signal_gate_for_test(&format!("{}:signalled", command.id));
    let (awaiting, release_awaiting) =
        install_kill_signal_gate_for_test(&format!("{}:awaiting-foreign-kill", command.id));
    let stop = stop_saved_session(storage.path());
    signalled.recv_timeout(Duration::from_secs(30)).unwrap();
    command
        .exited
        .recv_timeout(Duration::from_secs(10))
        .expect("the stop's signal ended the command");

    // Startup recovery replays the saved record while the kill is paused:
    // the command is gone and no exit marker has been written yet.
    let project = BgTaskRegistry::default();
    let (replayed_tx, replayed) = crossbeam_channel::bounded(1);
    let replay = {
        let project = project.clone();
        let storage = storage.path().to_path_buf();
        let id = command.id.clone();
        std::thread::spawn(move || {
            let result = without_named_task_scope(|| {
                project.recover_watch_task(&storage, SESSION, &id, None, None)
            });
            let _ = replayed_tx.send(());
            result
        })
    };
    crossbeam_channel::select! {
        recv(awaiting) -> _ => {
            let _ = release_awaiting.send(());
            // Keep the stop's kill paused. Only replay's own wait for that
            // kill keeps it from observing the command now, before the kill
            // has written its marker; without the wait it finishes here.
            let _ = replayed.recv_timeout(Duration::from_secs(2));
        }
        recv(replayed) -> _ => {}
    }
    finish_stop(release, stop);
    replay.join().unwrap().unwrap();

    let task = project
        .task_for_session(&command.id, SESSION)
        .expect("replay registers the command");
    assert_eq!(
        wait_until_terminal(&project, &task),
        BgTaskStatus::Killed,
        "a command the stop reported stopped must not read as fate unknown"
    );
    assert_eq!(
        read_task(&command.paths.json).unwrap().status,
        BgTaskStatus::Killed
    );
    project.detach();
}

#[test]
fn adopted_holder_leaves_another_registrys_kill_to_write_the_outcome() {
    let storage = tempfile::tempdir().unwrap();
    let command = SavedCommand::start(storage.path(), "bash-00000000000000c2");
    // Startup recovery adopts the running command for its project first.
    let project = BgTaskRegistry::default();
    without_named_task_scope(|| {
        project.recover_watch_task(storage.path(), SESSION, &command.id, None, None)
    })
    .unwrap();
    let task = project
        .task_for_session(&command.id, SESSION)
        .expect("startup recovery adopts the command");
    assert_eq!(
        task.lock_state().unwrap().metadata.status,
        BgTaskStatus::Running
    );

    let (signalled, release) =
        install_kill_signal_gate_for_test(&format!("{}:signalled", command.id));
    let stop = stop_saved_session(storage.path());
    signalled.recv_timeout(Duration::from_secs(30)).unwrap();
    command
        .exited
        .recv_timeout(Duration::from_secs(10))
        .expect("the stop's signal ended the command");
    // The project's watchdog sees its adopted command gone with no marker.
    project.reap_adopted_child(&task);
    finish_stop(release, stop);

    assert_eq!(
        wait_until_terminal(&project, &task),
        BgTaskStatus::Killed,
        "a command the stop reported stopped must not read as fate unknown"
    );
    assert_eq!(
        read_task(&command.paths.json).unwrap().status,
        BgTaskStatus::Killed
    );
    project.detach();
}

#[test]
fn replay_rechecks_for_a_kill_that_started_after_its_first_check() {
    let storage = tempfile::tempdir().unwrap();
    let command = SavedCommand::start(storage.path(), "bash-00000000000000c3");
    // Replay passes its first check while no kill is in flight, then pauses
    // before it probes the command.
    let (probing, release_probe) =
        install_kill_signal_gate_for_test(&format!("{}:before-exit-probe", command.id));
    let project = BgTaskRegistry::default();
    let (replayed_tx, replayed) = crossbeam_channel::bounded(1);
    let replay = {
        let project = project.clone();
        let storage = storage.path().to_path_buf();
        let id = command.id.clone();
        std::thread::spawn(move || {
            let result = without_named_task_scope(|| {
                project.recover_watch_task(&storage, SESSION, &id, None, None)
            });
            let _ = replayed_tx.send(());
            result
        })
    };
    probing.recv_timeout(Duration::from_secs(30)).unwrap();

    // Only now does the stop start its kill, and it pauses after its signal.
    let (signalled, release) =
        install_kill_signal_gate_for_test(&format!("{}:signalled", command.id));
    let stop = stop_saved_session(storage.path());
    signalled.recv_timeout(Duration::from_secs(30)).unwrap();
    command
        .exited
        .recv_timeout(Duration::from_secs(10))
        .expect("the stop's signal ended the command");

    // Replay probes a dead command with no marker while the kill is paused.
    // Only its recheck of the kill keeps it from recording the outcome as
    // unknown now; without the recheck it finishes during this wait.
    release_probe.send(()).unwrap();
    let _ = replayed.recv_timeout(Duration::from_secs(2));
    finish_stop(release, stop);
    replay.join().unwrap().unwrap();

    let task = project
        .task_for_session(&command.id, SESSION)
        .expect("replay registers the command");
    assert_eq!(
        wait_until_terminal(&project, &task),
        BgTaskStatus::Killed,
        "a command the stop reported stopped must not read as fate unknown"
    );
    assert_eq!(
        read_task(&command.paths.json).unwrap().status,
        BgTaskStatus::Killed
    );
    project.detach();
}

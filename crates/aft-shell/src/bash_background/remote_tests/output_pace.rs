//! A running job whose output the test paces record by record.

use super::*;
use crate::exec_remote::wire_fixture::{daemon_with_capabilities, Daemon, OUTPUT_BURST};

/// A job whose build server prints faster than AFT saves loses its stream: the
/// client drops a subscription whose buffer of 128 records is full. AFT must
/// follow the job again from the last record it wrote, with no byte missing or
/// repeated.
#[tokio::test]
async fn runon_output_faster_than_a_save_is_followed_again_and_stays_complete() {
    let (daemon, _dir, registry, task_id) = gated_output_job().await;
    let task = registry.task(&task_id).unwrap();
    // The held lock stands for a save that takes long: the worker can't record
    // its progress until it is released. A thread holds it, so that this test's
    // runtime can go on serving the fake runner.
    let (locked_tx, locked) = std::sync::mpsc::channel();
    let (release, released) = std::sync::mpsc::channel::<()>();
    let held = Arc::clone(&task);
    let holder = std::thread::spawn(move || {
        let _state = held.state.lock().unwrap();
        locked_tx.send(()).unwrap();
        let _ = released.recv();
    });
    locked.recv().unwrap();
    daemon.completion_gate.notify_one();
    wait_for("the full buffer must end the subscription", || {
        daemon
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|(header, _)| header.ty == subc_protocol::FrameType::Cancel)
            .then_some(())
    })
    .await;
    release.send(()).unwrap();
    holder.join().unwrap();
    assert_eq!(
        terminal(&registry, &task_id).await.info.status,
        BgTaskStatus::Completed
    );
    daemon.wait_for_requests("exec.attach", 1).await;
    assert_eq!(exec_runs(&daemon).len(), 1);
    assert_eq!(
        fs::read(&task.paths.stdout).unwrap(),
        vec![b'x'; 1 + OUTPUT_BURST as usize]
    );
}

/// A running `runon` job on a runner with [`Script::GatedOutput`], returned
/// once the first output record was written and saved.
pub(super) async fn gated_output_job() -> (Daemon, tempfile::TempDir, BgTaskRegistry, String) {
    let daemon = daemon_with_capabilities(
        Script::GatedOutput,
        &[
            "exec-remote/v1",
            exec::types::SUBMISSION_KEY_CAPABILITY,
            exec::types::PROGRESS_CAPABILITY,
        ],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let task_id = start_with_launch(
        &registry,
        dir.path(),
        crate::bash_background::RemoteLaunch {
            explicit_runon: true,
            ..launch(daemon.connection.clone())
        },
        crate::bash_background::HardKill::After(Duration::from_secs(30)),
    );
    daemon.output_gate.notify_one();
    wait_for("the first output must mark the job running", || {
        registry
            .remote_progress(&task_id, "session")
            .filter(|progress| progress.phase == RemotePhase::Running)
    })
    .await;
    (daemon, dir, registry, task_id)
}

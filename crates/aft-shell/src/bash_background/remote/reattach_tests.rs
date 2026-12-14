use super::fixture::*;
use super::*;
use crate::bash_background::persistence::read_task;
use crate::exec_remote::wire_fixture::{id, outage_daemon_with_replay, OutageReplay};
use tokio::sync::watch;

const TEST_LIMIT: Duration = Duration::from_secs(10);

async fn next_pause(pauses: &mut watch::Receiver<Duration>) -> Duration {
    tokio::time::timeout(TEST_LIMIT, pauses.changed())
        .await
        .expect("worker did not schedule a recovery pause")
        .unwrap();
    *pauses.borrow_and_update()
}

async fn expect_exit(exits: &mut watch::Receiver<u64>, pauses: &mut watch::Receiver<Duration>) {
    tokio::select! {
        biased;
        delay = next_pause(pauses) => panic!("retired worker scheduled another {delay:?} retry"),
        result = tokio::time::timeout(TEST_LIMIT, exits.changed()) => {
            result.expect("remote worker did not retire").unwrap();
        }
    }
}

#[tokio::test]
async fn exec_remote_reattach_does_not_retry_after_task_ends_during_backoff() {
    let daemon = outage_daemon_with_replay(OutageReplay::RejectedFrame).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let mut pauses = clock.control_pauses();
    let mut exits = clock.worker_exits();
    let (registry, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), "true");
    registry.resume_remote_task(&task_id).unwrap();
    let delay = next_pause(&mut pauses).await;
    let task = registry.task(&task_id).unwrap();
    registry.remote_terminal(&task, Verdict::Cancelled, None);
    clock.advance(delay);
    expect_exit(&mut exits, &mut pauses).await;
    assert_eq!(read_task(&paths.json).unwrap().status, BgTaskStatus::Killed);
    assert_eq!(daemon.methods("exec.attach").len(), 1);
    assert!(daemon.methods("exec.run").is_empty());
}

#[tokio::test]
async fn exec_remote_reattach_detach_retires_worker_and_replay_gets_outcome() {
    let daemon = outage_daemon_with_replay(OutageReplay::Finished).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let mut pauses = clock.control_pauses();
    let mut exits = clock.worker_exits();
    let original = registry();
    let task_id = start(&original, dir.path(), daemon.connection.clone());
    let delay = next_pause(&mut pauses).await;
    let paths = original.task(&task_id).unwrap().paths.clone();
    original.detach();
    // Let the next retry fall due so the test catches a worker ignoring detach.
    daemon.restore();
    clock.advance(delay);
    expect_exit(&mut exits, &mut pauses).await;
    assert!(daemon.methods("exec.attach").is_empty());
    let saved = read_task(&paths.json).unwrap();
    assert_eq!(saved.status, BgTaskStatus::Running);
    assert_eq!(saved.remote.unwrap().job_id, Some(id()));

    let successor = registry();
    successor.replay_session(dir.path(), "session").unwrap();
    expect_exit(&mut exits, &mut pauses).await;
    let done = read_task(&paths.json).unwrap();
    assert_eq!(done.status, BgTaskStatus::Completed);
    assert_eq!(fs::read(&paths.stdout).unwrap(), b"AB");
    assert_eq!(daemon.methods("exec.run").len(), 1, "never resubmit");
    let attaches = daemon.methods("exec.attach");
    assert_eq!(attaches.len(), 1);
    assert_eq!(attaches[0]["params"]["from_seq"], 2, "resume saved output");
}

#[tokio::test]
async fn exec_remote_reattach_hands_off_to_registry_that_already_replayed() {
    let daemon = outage_daemon_with_replay(OutageReplay::RejectedFrameOnce).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let mut pauses = clock.control_pauses();
    let mut exits = clock.worker_exits();
    let (_, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), "true");
    let original = registry();
    original.replay_session(dir.path(), "session").unwrap();
    next_pause(&mut pauses).await;
    let successor = registry();
    successor.replay_session(dir.path(), "session").unwrap();
    let old_task = original.task(&task_id).unwrap();
    let adopted_task = successor.task(&task_id).unwrap();
    assert!(Arc::ptr_eq(&old_task, &adopted_task));
    assert_eq!(remote_workers(&task_id), (1, 0), "no concurrent follower");

    original.detach();
    tokio::time::timeout(TEST_LIMIT, exits.wait_for(|count| *count == 2))
        .await
        .expect("the original worker must stop and its successor must finish")
        .unwrap();
    assert_eq!(remote_workers(&task_id), (2, 2));
    assert_eq!(
        read_task(&paths.json).unwrap().status,
        BgTaskStatus::Completed
    );
    assert_eq!(fs::read(&paths.stdout).unwrap(), b"AB");
    assert_eq!(daemon.methods("exec.attach").len(), 2);
    assert!(daemon.methods("exec.run").is_empty());
}

#[tokio::test]
async fn exec_remote_reattach_handoff_publishes_cancelled_call_in_successor() {
    let daemon = outage_daemon_with_replay(OutageReplay::RejectedFrame).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let mut pauses = clock.control_pauses();
    let mut exits = clock.worker_exits();
    let (_, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), "true");
    let original = registry();
    original.replay_session(dir.path(), "session").unwrap();
    next_pause(&mut pauses).await;
    let successor = registry();
    successor.replay_session(dir.path(), "session").unwrap();
    original.note_cancelled_call(&task_id, "session");

    original.detach();
    tokio::time::timeout(TEST_LIMIT, exits.wait_for(|count| *count == 1))
        .await
        .expect("the original worker must hand off before exiting")
        .unwrap();
    assert_eq!(
        successor.take_cancelled_call_notices("session"),
        vec![format!(
            "task {task_id} (job {}) from your cancelled call is still running; check it with bash_status or stop it with bash_kill",
            id()
        )]
    );
    assert!(successor.take_cancelled_call_notices("session").is_empty());

    successor.detach();
    tokio::time::timeout(TEST_LIMIT, exits.wait_for(|count| *count == 2))
        .await
        .expect("the successor worker must stop on detach")
        .unwrap();
}

#[tokio::test]
async fn exec_remote_reattach_rejected_frames_back_off_to_thirty_seconds() {
    let daemon = outage_daemon_with_replay(OutageReplay::RejectedFrame).await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let mut pauses = clock.control_pauses();
    let mut exits = clock.worker_exits();
    let (registry, task_id, _) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), "true");
    registry.resume_remote_task(&task_id).unwrap();
    for (index, ms) in [
        100, 200, 400, 800, 1_600, 3_200, 6_400, 12_800, 25_600, 30_000, 30_000,
    ]
    .into_iter()
    .enumerate()
    {
        let delay = next_pause(&mut pauses).await;
        assert_eq!(delay, Duration::from_millis(ms), "retry {index}");
        assert_eq!(daemon.methods("exec.attach").len(), index + 1);
        if index < 10 {
            clock.advance(delay);
        }
    }
    assert!(daemon.methods("exec.run").is_empty());
    registry.detach();
    expect_exit(&mut exits, &mut pauses).await;
}

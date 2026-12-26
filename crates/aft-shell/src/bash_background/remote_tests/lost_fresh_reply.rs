//! A build server took the fresh submission, but its answer never came back.

use super::*;

struct LostSubmissionReplies(PathBuf);

impl LostSubmissionReplies {
    fn new(root: &Path) -> Self {
        let root = test_clock_key(root);
        assert!(lost_submission_roots().lock().unwrap().insert(root.clone()));
        Self(root)
    }
}

impl Drop for LostSubmissionReplies {
    fn drop(&mut self) {
        lost_submission_roots().lock().unwrap().remove(&self.0);
    }
}

async fn fresh_reply_loss_never_runs_locally(restored: bool) {
    let daemon = review_daemon(
        Script::SubmissionFreshReplyLost,
        if restored { 2 } else { 1 },
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    ensure_git_fixture(dir.path());
    let _loss = LostSubmissionReplies::new(dir.path());
    let clock = PausedReattachClock::new(dir.path());
    let mut pauses = clock.control_pauses();
    if restored {
        stopped_draining_roots()
            .lock()
            .unwrap()
            .insert(dir.path().into());
    }
    let old = registry();
    let counter = dir.path().join("local-spawn-counter");
    let task_id = old
        .spawn_remote(
            launch(daemon.connection.clone()),
            SpawnPlan::Unsandboxed,
            "printf x >> \"$LOCAL_SPAWN_COUNTER\"",
            resolve_posix_shell(),
            "session".into(),
            dir.path().into(),
            HashMap::from([("LOCAL_SPAWN_COUNTER".into(), counter.display().to_string())]),
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
            None,
            dir.path().into(),
            crate::bash_background::TaskSlot::Background { max: 10 },
            true,
            false,
            Some(dir.path().into()),
        )
        .unwrap();
    let registry = if restored {
        remote_worker_exited(&task_id).await;
        drop(old);
        let restarted = registry();
        restarted.replay_session(dir.path(), "session").unwrap();
        restarted
    } else {
        old
    };
    let done = {
        let done = terminal(&registry, &task_id);
        tokio::pin!(done);
        loop {
            tokio::select! {
                done = &mut done => break done,
                changed = pauses.changed() => {
                    changed.unwrap();
                    let pause = *pauses.borrow_and_update();
                    clock.advance(pause);
                }
            }
        }
    };
    let local_spawns = match fs::read(&counter) {
        Ok(bytes) => bytes.len(),
        Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
        Err(error) => panic!("read local spawn counter: {error}"),
    };
    assert_eq!(
        local_spawns, 0,
        "an uncertain fresh submission must not also run locally"
    );
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    let runs = submission_runs(&daemon);
    assert!(
        runs.len() >= 2,
        "fresh dispatch must reach the fake executor"
    );
    assert_ne!(runs[0]["submission_key"], runs[1]["submission_key"]);
    for request in &runs[1..] {
        assert_eq!(request["submission_key"], runs[1]["submission_key"]);
    }
    let task = registry.task(&task_id).unwrap();
    let durable = read_task(&task.paths.json).unwrap();
    assert!(!durable.local_fallback_started);
    assert!(durable.child_pid.is_none());
    let remote = durable.remote.as_ref().unwrap();
    assert_eq!(
        serde_json::to_value(remote).unwrap()["submission"]["key"],
        runs[1]["submission_key"]
    );
    assert!(remote.terminal.is_none());
    assert!(remote.submission.as_ref().unwrap().refusal.is_none());
    assert!(remote.submission.as_ref().unwrap().fresh_key_used);
}

#[tokio::test]
async fn submission_review_fresh_reply_loss_never_runs_locally() {
    fresh_reply_loss_never_runs_locally(false).await;
}

#[tokio::test]
async fn submission_review_restored_fresh_reply_loss_never_runs_locally() {
    fresh_reply_loss_never_runs_locally(true).await;
}

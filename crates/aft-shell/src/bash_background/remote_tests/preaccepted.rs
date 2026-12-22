//! Recovery of a submission whose acceptance AFT never saw.

use super::*;
use crate::exec_remote::wire_fixture::{
    preaccepted_outage_daemon, EarlyAnswer, OutageDaemon, SubmissionOutage,
};

async fn preaccepted_recovery_fixture(
    answer: SubmissionOutage,
) -> (tempfile::TempDir, OutageDaemon, BgTaskRegistry, String) {
    let daemon = preaccepted_outage_daemon(answer).await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    let task_id = start_with_launch(
        &registry,
        dir.path(),
        launch,
        crate::bash_background::HardKill::After(Duration::from_secs(30)),
    );
    wait_for(
        "the lost submission must retry while the provider is away",
        || {
            let task = registry.observed_status(&task_id, "session", 0).unwrap();
            assert!(
                !task.info.status.is_terminal(),
                "abandoned before the provider returned: {task:?}"
            );
            (*daemon.refused_connects.borrow() >= 4).then_some(())
        },
    )
    .await;
    (dir, daemon, registry, task_id)
}

fn assert_no_preaccepted_local_run(registry: &BgTaskRegistry, task_id: &str) {
    let task = registry.task(task_id).unwrap();
    let metadata = read_task(&task.paths.json).unwrap();
    assert!(!metadata.local_fallback_started);
    assert!(metadata.child_pid.is_none());
}

/// A job whose first submission was lost. The runner opens the stream of each
/// resubmission at once with a progress record that names no job, then gives
/// `answers` in turn, repeating the last one.
struct EarlyStream {
    daemon: OutageDaemon,
    registry: BgTaskRegistry,
    task_id: String,
    clock: PausedReattachClock,
    pauses: tokio::sync::watch::Receiver<Duration>,
    dir: tempfile::TempDir,
}

impl EarlyStream {
    async fn start(answers: &'static [EarlyAnswer]) -> Self {
        let daemon = preaccepted_outage_daemon(SubmissionOutage::Early(answers)).await;
        let dir = tempfile::tempdir().unwrap();
        let clock = PausedReattachClock::new(dir.path());
        let pauses = clock.control_pauses();
        let registry = registry();
        let mut launch = launch(daemon.connection.clone());
        launch.explicit_runon = true;
        let task_id = start_with_launch(
            &registry,
            dir.path(),
            launch,
            crate::bash_background::HardKill::After(Duration::from_secs(30)),
        );
        Self {
            daemon,
            registry,
            task_id,
            clock,
            pauses,
            dir,
        }
    }

    /// End the worker's next pause and return its length.
    async fn pass_pause(&mut self) -> Duration {
        tokio::time::timeout(Duration::from_secs(30), self.pauses.changed())
            .await
            .expect("recovery must pause before another attempt")
            .unwrap();
        let pause = *self.pauses.borrow_and_update();
        self.clock.advance(pause);
        pause
    }

    /// Wait until the open stream has reported progress.
    async fn after_progress(&self) {
        let task = self.registry.task(&self.task_id).unwrap();
        wait_for("the early stream must report progress", || {
            let state = task.state.lock().unwrap();
            state.remote_admission_progress.is_some().then_some(())
        })
        .await;
    }

    /// Follow the job to its end, passing every pause on the way.
    async fn finish(&mut self) -> (BgTaskSnapshot, Vec<u64>) {
        let (registry, task_id) = (self.registry.clone(), self.task_id.clone());
        let done = terminal(&registry, &task_id);
        tokio::pin!(done);
        let mut pauses = Vec::new();
        loop {
            tokio::select! {
                done = &mut done => return (done, pauses),
                pause = self.pass_pause() => pauses.push(pause.as_millis() as u64),
            }
            assert!(pauses.len() < 20, "recovery must end: {pauses:?}");
        }
    }

    fn submission(&self) -> KeyedSubmission {
        let task = self.registry.task(&self.task_id).unwrap();
        let saved = read_task(&task.paths.json).unwrap();
        saved.remote.unwrap().submission.unwrap()
    }

    fn assert_completed_once(&self, done: &BgTaskSnapshot) {
        assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
        let task = self.registry.task(&self.task_id).unwrap();
        assert_eq!(fs::read(&task.paths.stdout).unwrap(), b"AB");
        assert_no_preaccepted_local_run(&self.registry, &self.task_id);
    }
}

#[tokio::test]
async fn runon_preaccepted_early_stream_acceptance_attaches_and_ends_the_interruption() {
    let mut job = EarlyStream::start(&[EarlyAnswer::Accepted]).await;
    let (done, _) = job.finish().await;
    job.assert_completed_once(&done);
    let runs = job.daemon.methods("exec.run");
    assert_eq!(runs.len(), 2, "one dispatch and one resubmission");
    assert_eq!(runs[0]["params"], runs[1]["params"]);
    assert_eq!(job.daemon.methods("exec.attach").len(), 1);
    let submission = job.submission();
    assert!(submission.reattached);
    assert_eq!(
        (submission.recovery_started_at_ms, submission.attempts),
        (None, 0)
    );
}

/// The refusal names a job AFT has not seen, and it comes on the last attempt.
#[tokio::test]
async fn runon_preaccepted_early_stream_late_never_accepted_still_sends_one_fresh_key() {
    use EarlyAnswer::*;
    let mut job = EarlyStream::start(&[
        Error,
        Error,
        Error,
        Error,
        Error,
        Error,
        Error,
        NeverAccepted,
    ])
    .await;
    let (done, pauses) = job.finish().await;
    job.assert_completed_once(&done);
    assert_eq!(
        pauses,
        [100, 200, 400, 800, 1_600, 3_200, 6_400, 12_800, 100],
        "the fresh key gets its own attempts"
    );
    let runs = job.daemon.methods("exec.run");
    assert_eq!(runs.len(), 10);
    let key = |run: &serde_json::Value| run["params"]["submission_key"].clone();
    assert!(runs[..9].iter().all(|run| key(run) == key(&runs[0])));
    assert_ne!(key(&runs[9]), key(&runs[0]));
    let task = job.registry.task(&job.task_id).unwrap();
    let saved = read_task(&task.paths.json).unwrap().remote.unwrap();
    assert!(
        !saved.inputs_copied(),
        "the refused job's copy says nothing about the fresh job's"
    );
    assert!(job.daemon.methods("exec.attach").is_empty());
}

#[tokio::test]
async fn runon_preaccepted_early_stream_errors_are_spaced_and_end() {
    let mut job = EarlyStream::start(&[EarlyAnswer::Error]).await;
    let (done, pauses) = job.finish().await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    assert_eq!(
        pauses,
        [100, 200, 400, 800, 1_600, 3_200, 6_400, 12_800],
        "an open stream must not restart the pauses"
    );
    assert!(
        done.output_preview
            .contains("remote outcome unknown; keyed recovery unavailable or exhausted"),
        "{done:?}"
    );
    let runs = job.daemon.methods("exec.run");
    assert_eq!(runs.len(), 9, "one dispatch and eight resubmissions");
    assert!(runs.iter().all(|run| run["params"] == runs[0]["params"]));
    assert_no_preaccepted_local_run(&job.registry, &job.task_id);
}

/// The resubmission's stream stays open long enough to end the first
/// interruption, then fails an hour later, still without an acceptance.
#[tokio::test]
async fn runon_preaccepted_separate_interruptions_each_get_a_recovery_window() {
    let mut job = EarlyStream::start(&[EarlyAnswer::Hold, EarlyAnswer::Accepted]).await;
    assert_eq!(job.pass_pause().await, Duration::from_millis(100));
    job.after_progress().await;
    job.clock.advance(Duration::from_secs(60 * 60));
    job.daemon.interrupt_submission();
    assert_eq!(
        job.pass_pause().await,
        Duration::from_millis(100),
        "a later outage starts with the shortest pause"
    );
    let (done, _) = job.finish().await;
    job.assert_completed_once(&done);
    let submission = job.submission();
    assert_eq!(
        (submission.recovery_started_at_ms, submission.attempts),
        (None, 0),
        "successful recovery must durably retire both its deadline and attempts"
    );
    let runs = job.daemon.methods("exec.run");
    assert_eq!(
        runs.len(),
        3,
        "one dispatch and one keyed recovery per interruption"
    );
    assert!(runs.iter().all(|run| run["params"] == runs[0]["params"]));
    assert_eq!(job.daemon.methods("exec.attach").len(), 1);
}

#[tokio::test]
async fn runon_preaccepted_early_stream_that_fails_soon_keeps_its_attempts() {
    let mut job = EarlyStream::start(&[EarlyAnswer::Hold, EarlyAnswer::Accepted]).await;
    assert_eq!(job.pass_pause().await, Duration::from_millis(100));
    job.after_progress().await;
    job.clock.advance(Duration::from_secs(29));
    job.daemon.interrupt_submission();
    assert_eq!(
        job.pass_pause().await,
        Duration::from_millis(200),
        "a stream open for less than the settling time ends nothing"
    );
    let (done, _) = job.finish().await;
    job.assert_completed_once(&done);
}

/// The runner rejects the repeated request, but the first one may have been
/// accepted, so the job must not be reported as never run.
#[tokio::test]
async fn runon_preaccepted_early_stream_invalid_params_leaves_the_outcome_unknown() {
    let mut job = EarlyStream::start(&[EarlyAnswer::InvalidParams]).await;
    let (done, _) = job.finish().await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    assert!(
        done.output_preview.contains("original job outcome unknown"),
        "{done:?}"
    );
    assert!(!done.output_preview.contains("was not run"), "{done:?}");
    assert_eq!(job.daemon.methods("exec.run").len(), 2);
    assert_no_preaccepted_local_run(&job.registry, &job.task_id);
}

#[tokio::test]
async fn runon_preaccepted_early_stream_cancel_stops_resubmission() {
    let mut job = EarlyStream::start(&[EarlyAnswer::Hold, EarlyAnswer::Accepted]).await;
    job.pass_pause().await;
    job.after_progress().await;
    let (killing, task_id) = (job.registry.clone(), job.task_id.clone());
    let pending = tokio::task::spawn_blocking(move || killing.kill(&task_id, "session"))
        .await
        .unwrap()
        .unwrap_err();
    assert!(pending.contains("no job id was received"), "{pending}");
    job.daemon.interrupt_submission();
    let (done, _) = job.finish().await;
    assert!(done.info.status.is_terminal(), "{done:?}");
    assert_ne!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    remote_worker_exited(&job.task_id).await;
    assert_eq!(job.daemon.methods("exec.run").len(), 2);
    assert_no_preaccepted_local_run(&job.registry, &job.task_id);
}

/// Without a job ID, a restarted AFT can't follow the job. It must neither
/// send the command again nor claim that it never ran.
#[tokio::test]
async fn runon_preaccepted_early_stream_restart_does_not_resubmit() {
    let mut job = EarlyStream::start(&[EarlyAnswer::Hold]).await;
    job.pass_pause().await;
    job.after_progress().await;
    let submission = job.submission();
    assert_eq!(submission.attempts, 1);
    assert!(submission.recovery_started_at_ms.is_some());
    job.registry.detach();
    remote_worker_exited(&job.task_id).await;
    job.registry = registry();
    job.registry
        .replay_session(job.dir.path(), "session")
        .unwrap();
    let (done, _) = job.finish().await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    assert!(
        done.output_preview
            .contains("acceptance job ID was not persisted; command was not resubmitted"),
        "{done:?}"
    );
    assert_eq!(job.daemon.methods("exec.run").len(), 2);
    assert_no_preaccepted_local_run(&job.registry, &job.task_id);
}

#[tokio::test]
async fn runon_preaccepted_route_reopens_after_long_admission_wait() {
    let (_dir, daemon, registry, task_id) =
        preaccepted_recovery_fixture(SubmissionOutage::NeverAccepted).await;
    let task = registry.task(&task_id).unwrap();
    {
        let mut state = task.state.lock().unwrap();
        // Windows placement can outlive AFT's estimate of the runner's queue
        // limit. Recovery needs its own window after the route closes.
        state.metadata.started_at = unix_millis() - 20 * 60 * 1000;
        registry.persist_task(&task.paths, &state.metadata).unwrap();
    }
    daemon.restore();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    assert_eq!(fs::read(&task.paths.stdout).unwrap(), b"AB");
    assert_no_preaccepted_local_run(&registry, &task_id);
}

#[tokio::test]
async fn runon_preaccepted_accepted_answer_attaches_without_fresh_submission() {
    let (_dir, daemon, registry, task_id) =
        preaccepted_recovery_fixture(SubmissionOutage::Accepted).await;
    daemon.restore();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    let runs = daemon.methods("exec.run");
    assert_eq!(runs.len(), 2, "one dispatch and one same-key recovery");
    assert_eq!(runs[0]["params"], runs[1]["params"]);
    let attaches = daemon.methods("exec.attach");
    assert_eq!(attaches.len(), 1);
    assert_eq!(attaches[0]["params"]["job_id"], id().to_string());
    assert_eq!(attaches[0]["params"]["from_seq"], 0);
    assert_eq!(
        fs::read(&registry.task(&task_id).unwrap().paths.stdout).unwrap(),
        b"AB"
    );
    assert_no_preaccepted_local_run(&registry, &task_id);
}

#[tokio::test]
async fn runon_preaccepted_never_accepted_resubmits_exactly_once_with_fresh_key() {
    let (_dir, daemon, registry, task_id) =
        preaccepted_recovery_fixture(SubmissionOutage::NeverAccepted).await;
    daemon.restore();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Completed, "{done:?}");
    let runs = daemon.methods("exec.run");
    assert_eq!(runs.len(), 3);
    assert_eq!(runs[0]["params"], runs[1]["params"]);
    assert_ne!(
        runs[1]["params"]["submission_key"],
        runs[2]["params"]["submission_key"]
    );
    assert!(runs[2]["params"].get("resume_from_seq").is_none());
    assert!(daemon.methods("exec.attach").is_empty());
    assert_no_preaccepted_local_run(&registry, &task_id);
}

#[tokio::test]
async fn runon_preaccepted_exhausted_recovery_is_fate_unknown() {
    let daemon = preaccepted_outage_daemon(SubmissionOutage::NeverAccepted).await;
    let dir = tempfile::tempdir().unwrap();
    let registry = registry();
    let mut launch = launch(daemon.connection.clone());
    launch.explicit_runon = true;
    let task_id = start_with_launch(
        &registry,
        dir.path(),
        launch,
        crate::bash_background::HardKill::After(Duration::from_secs(30)),
    );
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    assert!(
        *daemon.refused_connects.borrow() >= 4,
        "a restarting provider must get more than a single catalog probe"
    );
    assert!(
        done.output_preview
            .contains("remote outcome unknown; keyed recovery unavailable or exhausted"),
        "{done:?}"
    );
    assert_eq!(daemon.methods("exec.run").len(), 1);
    assert!(daemon.methods("exec.attach").is_empty());
    assert_no_preaccepted_local_run(&registry, &task_id);
}

#[tokio::test]
async fn runon_preaccepted_ambiguous_keyed_answer_is_not_resubmitted() {
    let (_dir, daemon, registry, task_id) =
        preaccepted_recovery_fixture(SubmissionOutage::Ambiguous).await;
    daemon.restore();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::FateUnknown, "{done:?}");
    let runs = daemon.methods("exec.run");
    assert_eq!(
        runs.len(),
        2,
        "an ambiguous answer cannot authorize another run"
    );
    assert_eq!(runs[0]["params"], runs[1]["params"]);
    assert!(daemon.methods("exec.attach").is_empty());
    assert!(done
        .output_preview
        .contains("remote outcome unknown; keyed recovery unavailable or exhausted"));
    assert_no_preaccepted_local_run(&registry, &task_id);
}

#[tokio::test]
async fn runon_preaccepted_recovery_window_is_persisted_and_retention_bounded() {
    let dir = tempfile::tempdir().unwrap();
    let (registry, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), dir.path().join("unused-connection"), "true");
    let task = registry.task(&task_id).unwrap();
    {
        let mut state = task.state.lock().unwrap();
        let remote = state.metadata.remote.as_mut().unwrap();
        remote.accepted = false;
        remote.submission = Some(KeyedSubmission {
            key: "aft:interrupted".into(),
            created_at_ms: 100_000,
            request_digest: "unused".into(),
            attempts: 1,
            recovery_started_at_ms: Some(200_000),
            fresh_key_used: false,
            resuming: true,
            reattached: false,
            refusal: None,
        });
    }
    let mut sink = TaskSink::new(&registry, task.clone()).unwrap();
    sink.begin_submission_recovery().unwrap();
    let metadata = read_task(&paths.json).unwrap();
    let mut submission = metadata
        .remote
        .as_ref()
        .unwrap()
        .submission
        .clone()
        .unwrap();
    assert_eq!(submission.recovery_started_at_ms, Some(200_000));
    assert_eq!(submission.expires_at(&metadata), 230_000);
    submission.created_at_ms = 1;
    submission.recovery_started_at_ms = Some(86_400_000);
    assert_eq!(submission.expires_at(&metadata), 86_400_001);
    sink.accepted(&Accepted::new(id(), 1)).unwrap();
    let accepted = read_task(&paths.json).unwrap().remote.unwrap();
    let submission = accepted.submission.unwrap();
    assert_eq!(submission.recovery_started_at_ms, None);
    assert_eq!(submission.attempts, 0);
}

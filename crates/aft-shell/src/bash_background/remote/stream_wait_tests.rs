use super::super::fixture::*;
use super::seams::{wait_for, DrainingGate};
use super::*;
use crate::bash_background::persistence::{read_task, write_task};
use crate::exec_remote::wire_fixture::{daemon, daemon_with_capabilities, id, Daemon, Script};

const TEST_LIMIT: Duration = Duration::from_secs(30);

/// A remote job whose runner accepted it and then stays silent. Its clock is
/// paused, so the safety recheck comes only when a test advances the clock:
/// anything else that wakes the output loop shows up as an extra wait.
struct QuietJob {
    daemon: Daemon,
    dir: tempfile::TempDir,
    clock: PausedReattachClock,
    waits: watch::Receiver<u64>,
    registry: BgTaskRegistry,
    task: Arc<BgTask>,
}

impl QuietJob {
    async fn new() -> Self {
        let daemon = daemon(Script::AcceptedCancelWithGatedProof, "exec-remote/v1").await;
        let dir = tempfile::tempdir().unwrap();
        let clock = PausedReattachClock::new(dir.path());
        let waits = clock.stream_waits();
        let registry = registry();
        let task_id = start(&registry, dir.path(), daemon.connection.clone());
        let task = registry.task(&task_id).unwrap();
        wait_for("the runner must start the job", || {
            let state = task.state.lock().unwrap();
            state.metadata.remote.as_ref()?.started.as_ref().map(|_| ())
        })
        .await;
        let mut job = Self {
            daemon,
            dir,
            clock,
            waits,
            registry,
            task,
        };
        job.settle().await;
        job
    }

    /// Wait until the loop has read every record and sleeps, and return how
    /// often it went to sleep. A loop that wakes on its own never settles.
    async fn settle(&mut self) -> u64 {
        for _ in 0..20 {
            self.waits.borrow_and_update();
            let quiet = Duration::from_millis(300);
            if tokio::time::timeout(quiet, self.waits.changed())
                .await
                .is_err()
            {
                return *self.waits.borrow();
            }
        }
        panic!("the output loop of a quiet job keeps waking");
    }

    async fn after_waits(&mut self, count: u64) {
        tokio::time::timeout(TEST_LIMIT, self.waits.wait_for(|waits| *waits >= count))
            .await
            .expect("the output loop must go back to sleep")
            .unwrap();
    }

    /// Hold the loop at `gate`, change the task there, then let it go on.
    async fn change_at(&self, gate: DrainingGate, change: impl FnOnce(&Self)) {
        let mut held = HeldDrainingGate::arm(self.dir.path(), gate);
        self.clock.advance(SAFETY_RECHECK);
        held.reached().await;
        change(self);
        held.release();
    }

    /// The clock stands still from here on, so only a signal can end the wait.
    async fn cancel_is_sent(&self) {
        tokio::time::timeout(TEST_LIMIT, self.daemon.wait_for_requests("exec.cancel", 1))
            .await
            .expect("the cancel must reach the runner without a recheck");
        assert_eq!(cancel_requests(&self.daemon).len(), 1);
    }

    async fn ends_as_killed(&self) {
        self.daemon.completion_gate.notify_one();
        let done = terminal(&self.registry, &self.task.task_id).await;
        assert_eq!(done.info.status, BgTaskStatus::Killed);
    }
}

#[tokio::test(start_paused = true)]
async fn quiet_stream_hour_costs_one_wake_per_second() {
    let changes = ControlChanges::default();
    let mut control = ControlWait::new(&changes);
    let root = Path::new("no-test-clock");
    let end = tokio::time::Instant::now() + Duration::from_secs(3600);
    let mut wakes = 0;
    while tokio::time::Instant::now() < end {
        control.begin_check(root).await;
        control.changed(root, None).await;
        wakes += 1;
    }
    // Waking every 50 ms would be 72,000.
    assert!((3590..=3600).contains(&wakes), "{wakes} wakes in an hour");
}

#[tokio::test(start_paused = true)]
async fn pending_cancel_deadline_ends_the_wait_before_the_recheck() {
    let changes = ControlChanges::default();
    let mut control = ControlWait::new(&changes);
    let start = tokio::time::Instant::now();
    let deadline = start + Duration::from_millis(200);
    control.begin_check(Path::new("no-test-clock")).await;
    control
        .changed(Path::new("no-test-clock"), Some(deadline))
        .await;
    let now = tokio::time::Instant::now();
    assert!(now >= deadline && now < start + SAFETY_RECHECK);
}

#[tokio::test]
async fn quiet_remote_job_wakes_only_for_the_safety_recheck() {
    let mut job = QuietJob::new().await;
    let before = job.settle().await;
    for second in 1..=10 {
        job.clock.advance(SAFETY_RECHECK);
        job.after_waits(before + second).await;
    }
    assert_eq!(job.settle().await, before + 10);
}

#[tokio::test]
async fn cancel_between_check_and_wait_is_not_lost() {
    let job = QuietJob::new().await;
    job.change_at(DrainingGate::StreamBeforeWait, |job| {
        assert!(job.registry.record_remote_cancel(&job.task).unwrap());
    })
    .await;
    job.cancel_is_sent().await;
    job.ends_as_killed().await;
}

#[tokio::test]
async fn cancel_between_registration_and_check_is_not_lost() {
    let job = QuietJob::new().await;
    job.change_at(DrainingGate::StreamBeforeCheck, |job| {
        assert!(job.registry.record_remote_cancel(&job.task).unwrap());
    })
    .await;
    job.cancel_is_sent().await;
    job.ends_as_killed().await;
}

#[tokio::test]
async fn cancel_during_the_wait_wakes_the_loop() {
    let job = QuietJob::new().await;
    assert!(job.registry.record_remote_cancel(&job.task).unwrap());
    job.cancel_is_sent().await;
    job.ends_as_killed().await;
}

#[tokio::test]
async fn remote_command_end_is_not_announced_until_the_runner_confirms_its_stop() {
    let job = QuietJob::new().await;
    let mut end = job
        .registry
        .command_end(&job.task.task_id, &job.task.session_id)
        .unwrap();
    assert!(job.registry.record_remote_cancel(&job.task).unwrap());
    job.cancel_is_sent().await;
    assert!(*end.borrow() == CommandEnd::Pending);

    job.daemon.completion_gate.notify_one();
    let end = tokio::time::timeout(TEST_LIMIT, end.wait_for(|end| *end != CommandEnd::Pending))
        .await
        .expect("the runner's proof did not announce the command's end")
        .unwrap();
    assert!(*end == CommandEnd::Finished);
}

/// An owner's pause records its intent with a single `notify_one`, which any
/// other waiter on the task can take. The loop must still see it.
#[tokio::test]
async fn owner_pause_reaches_the_loop_at_every_point() {
    for gate in [
        None,
        Some(DrainingGate::StreamBeforeCheck),
        Some(DrainingGate::StreamBeforeWait),
    ] {
        let job = QuietJob::new().await;
        let pause = |job: &QuietJob| job.registry.record_owner_pause_intent(&job.task).unwrap();
        match gate {
            Some(gate) => job.change_at(gate, pause).await,
            None => pause(&job),
        }
        job.cancel_is_sent().await;
        remote_worker_exited(&job.task.task_id).await;
        assert_saved_paused(&job.task.paths.json);
    }
}

#[tokio::test]
async fn task_ended_elsewhere_stops_the_loop_at_every_point() {
    for gate in [
        None,
        Some(DrainingGate::StreamBeforeCheck),
        Some(DrainingGate::StreamBeforeWait),
    ] {
        let job = QuietJob::new().await;
        let end = |job: &QuietJob| {
            job.registry
                .remote_terminal(&job.task, Verdict::Cancelled, None);
        };
        match gate {
            Some(gate) => job.change_at(gate, end).await,
            None => end(&job),
        }
        remote_worker_exited(&job.task.task_id).await;
        assert!(cancel_requests(&job.daemon).is_empty());
    }
}

/// The cancel intent is written without any signal and the clock stands still,
/// so only the check between two records can find it.
#[tokio::test]
async fn continuous_output_is_checked_for_a_cancel_between_records() {
    let daemon = daemon(Script::Continuous, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let _clock = PausedReattachClock::new(dir.path());
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for("continuous output must be flowing", || {
        (fs::metadata(&task.paths.stdout).unwrap().len() >= 11).then_some(())
    })
    .await;
    {
        let mut state = task.state.lock().unwrap();
        state.metadata.remote.as_mut().unwrap().cancel_requested = true;
    }
    daemon.wait_for_requests("exec.cancel", 1).await;
    assert_eq!(
        terminal(&registry, &task_id).await.info.status,
        BgTaskStatus::Killed
    );
}

#[tokio::test]
async fn cancel_before_acceptance_is_sent_once_the_job_id_arrives() {
    let daemon = daemon_with_capabilities(
        Script::PlacementWait { job_id: false },
        &["exec-remote/v1", exec::types::PROGRESS_CAPABILITY],
        1,
    )
    .await;
    let dir = tempfile::tempdir().unwrap();
    let clock = PausedReattachClock::new(dir.path());
    let mut waits = clock.stream_waits();
    let registry = registry();
    let task_id = start(&registry, dir.path(), daemon.connection.clone());
    let task = registry.task(&task_id).unwrap();
    wait_for("placement progress must arrive", || {
        let state = task.state.lock().unwrap();
        state.remote_admission_progress.as_ref().map(|_| ())
    })
    .await;
    waits.borrow_and_update();
    assert!(registry.record_remote_cancel(&task).unwrap());
    // The loop saw the cancel, has no job to name, and waits for its id.
    tokio::time::timeout(TEST_LIMIT, waits.changed())
        .await
        .expect("the loop must keep waiting for the job id")
        .unwrap();
    assert!(cancel_requests(&daemon).is_empty());

    daemon.acceptance_gate.notify_one();
    let done = terminal(&registry, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    let cancels = cancel_requests(&daemon);
    assert_eq!(cancels.len(), 1);
    assert_eq!(cancels[0]["params"]["job_id"], id().to_string());
}

/// The cancel was recorded before the worker, and so the loop, existed.
#[tokio::test]
async fn cancel_recorded_before_the_loop_starts_is_sent() {
    let daemon = daemon(Script::AcceptedCancelWithGatedProof, "exec-remote/v1").await;
    let dir = tempfile::tempdir().unwrap();
    let _clock = PausedReattachClock::new(dir.path());
    let (original, task_id, paths) =
        persist_accepted_with_snapshot(dir.path(), daemon.connection.clone(), "true");
    let mut saved = read_task(&paths.json).unwrap();
    saved.remote.as_mut().unwrap().cancel_requested = true;
    write_task(&paths.json, &saved).unwrap();
    original.dual_write_task(&paths, &saved);
    drop(original);
    let restarted = registry();
    restarted.replay_session(dir.path(), "session").unwrap();
    daemon.completion_gate.notify_one();
    let done = terminal(&restarted, &task_id).await;
    assert_eq!(done.info.status, BgTaskStatus::Killed);
    assert_eq!(cancel_requests(&daemon).len(), 1);
}

use super::*;

#[cfg(unix)]
#[tokio::test]
async fn a02_observation_polls_the_live_child_once() {
    let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
    let child = std::process::Command::new("sleep")
        .arg("10")
        .spawn()
        .unwrap();
    *task.test_lock_state().unwrap().runtime_mut() =
        aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(Some(child.into()));
    let registry = ctx.bash_background();
    let observation = observe_deferred_bash_wait(
        registry.clone(),
        task.task_id().to_owned(),
        task.session_id().to_owned(),
        false,
        false,
        None,
        None,
    )
    .await;
    let polls = aft_engine::test_bridge::bash_remote::child_polls(&registry);
    if let aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(Some(mut child)) =
        std::mem::replace(
            task.test_lock_state().unwrap().runtime_mut(),
            aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(None),
        )
    {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    assert!(!observation.target_finished);
    assert_eq!(polls, 1, "each observation must poll the actual child");
}

/// A held call observes its task once per poll interval (and on every
/// terminal transition in the registry). Those observations must not
/// build task snapshots, which open task files on disk: with many held
/// calls, per-observation snapshots kept the blocking pool busy.
#[cfg(unix)]
#[tokio::test]
async fn deferred_wait_observations_build_no_snapshots() {
    const OBSERVATIONS: u64 = 50;
    let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
    let child = std::process::Command::new("sleep")
        .arg("10")
        .spawn()
        .unwrap();
    *task.test_lock_state().unwrap().runtime_mut() =
        aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(Some(child.into()));
    let registry = ctx.bash_background();
    let snapshots_before = aft_engine::test_bridge::bash_remote::snapshots_built(&registry);
    let mut finished = 0;
    for _ in 0..OBSERVATIONS {
        let observation = observe_deferred_bash_wait(
            registry.clone(),
            task.task_id().to_owned(),
            task.session_id().to_owned(),
            false,
            false,
            None,
            None,
        )
        .await;
        finished += u64::from(observation.target_finished);
    }
    let polls = aft_engine::test_bridge::bash_remote::child_polls(&registry);
    let snapshots =
        aft_engine::test_bridge::bash_remote::snapshots_built(&registry) - snapshots_before;
    // End the child while it is still running, then check that a finished
    // task is reported finished without a snapshot either.
    if let aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(Some(mut child)) =
        std::mem::replace(
            task.test_lock_state().unwrap().runtime_mut(),
            aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(None),
        )
    {
        child.kill().unwrap();
        child.wait().unwrap();
    }
    task.test_lock_state().unwrap().metadata_mut().status =
        crate::protocol::BgTaskStatus::Completed;
    let terminal = observe_deferred_bash_wait(
        registry.clone(),
        task.task_id().to_owned(),
        task.session_id().to_owned(),
        false,
        false,
        None,
        None,
    )
    .await;
    let missing = observe_deferred_bash_wait(
        registry.clone(),
        "bash-00000000000000ff".into(),
        task.session_id().to_owned(),
        false,
        false,
        None,
        None,
    )
    .await;
    let snapshots_total =
        aft_engine::test_bridge::bash_remote::snapshots_built(&registry) - snapshots_before;
    eprintln!(
        "deferred wait observations={OBSERVATIONS} child_polls={polls} snapshots={snapshots_total}"
    );
    assert_eq!(finished, 0, "a running task was reported finished");
    assert_eq!(polls, OBSERVATIONS, "each observation must poll the child");
    assert_eq!(snapshots, 0, "running-task observations built snapshots");
    assert!(terminal.target_finished);
    assert!(missing.target_finished, "an unknown task ends the wait");
    assert_eq!(snapshots_total, 0, "observations built snapshots");
}

async fn deferred_wait_limit(worker_session: bool, explicit_timeout: Option<u64>) -> u64 {
    let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(explicit_timeout);
    let registry = ctx.bash_background();
    registry.begin_wait_mode_session(&task.session_id(), &task.task_id());
    assert!(registry.signal_wait_mode_detach(&task.session_id()));
    let observation = observe_deferred_bash_wait(
        registry.clone(),
        task.task_id().to_owned(),
        task.session_id().to_owned(),
        true,
        worker_session,
        Some(Duration::from_millis(1_800_000)),
        None,
    )
    .await;
    assert!(!observation.target_finished);
    assert!(observation.detach_pending);
    registry.end_wait_mode_session(&task.session_id(), &task.task_id());
    registry
        .hard_kill_deadline(&task.task_id(), &task.session_id())
        .unwrap()
        .limit_ms
}

#[tokio::test]
async fn head_deferred_wait_preserves_default_hard_kill() {
    assert_eq!(deferred_wait_limit(false, None).await, 1_800_000);
}

#[tokio::test]
async fn worker_deferred_wait_renews_default_hard_kill() {
    assert!(deferred_wait_limit(true, None).await >= 1_801_900);
}

#[tokio::test]
async fn worker_deferred_wait_preserves_explicit_hard_kill() {
    assert_eq!(deferred_wait_limit(true, Some(45_000)).await, 45_000);
}

/// The pre-built cap handoff the deadline path answers with carries
/// the caller's role into the wait-limit text.
#[test]
fn blocking_cap_handoff_is_worded_per_role() {
    let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
    for worker_session in [true, false] {
        let response = blocking_cap_handoff_response(
            ctx.bash_background(),
            task.task_id(),
            task.session_id(),
            "cap-handoff",
            1_800_000,
            worker_session,
            worker_session,
        );
        assert!(response.success, "{response:?}");
        assert_eq!(
            response.data["task_id"].as_str(),
            Some(task.task_id()),
            "cap handoff keeps the task id: {response:?}"
        );
        assert_eq!(response.data["status"], "running");
        let output = response.data["output"]
            .as_str()
            .expect("cap handoff has output");
        if worker_session {
            assert!(
                output.contains("It won't wake you when it finishes"),
                "worker cap handoff keeps the no-wake wording: {output}"
            );
            assert!(!output.contains("completion reminder"), "{output}");
        } else {
            assert!(
                !output.contains("won't wake you"),
                "main-session cap handoff must not say the task won't wake it: {output}"
            );
            assert!(
                    output.contains("A completion reminder will be delivered automatically when it finishes; don't poll bash_status."),
                    "main-session cap handoff must promise the reminder: {output}"
                );
        }
    }
}

/// The startup-deadline cap handoff carries the caller's role into the
/// wait-limit text.
#[test]
fn startup_deadline_cap_handoff_is_worded_per_role() {
    let executor = Executor::new();
    let (_dir, root) = super::super::test_support::test_root("bash-startup-cap-role");
    for worker_session in [true, false] {
        let response = startup_deadline_response(
            "deadline-cap",
            &crate::bash_background::StartupOutcome::Task("bash-deadline-cap".into()),
            200,
            Some(1_800_000),
            false,
            worker_session,
            worker_session,
            &executor,
            &root,
            &JobCancellation::new(),
            true,
            crate::bash_background::BashStartupStep::Admission,
        );
        assert!(response.success, "{response:?}");
        let output = response.data["output"]
            .as_str()
            .expect("cap handoff has output");
        if worker_session {
            assert!(
                output.contains("It won't wake you when it finishes"),
                "worker cap handoff keeps the no-wake wording: {output}"
            );
            assert!(!output.contains("completion reminder"), "{output}");
        } else {
            assert!(
                !output.contains("won't wake you"),
                "main-session cap handoff must not say the task won't wake it: {output}"
            );
            assert!(
                    output.contains("A completion reminder will be delivered automatically when it finishes; don't poll bash_status."),
                    "main-session cap handoff must promise the reminder: {output}"
                );
        }
    }
}

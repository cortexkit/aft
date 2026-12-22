use super::*;
use crate::commands::bash_orchestrate::{decide_bash_step, BashStep};

/// A background `runon` command refused before launch answers the launch call
/// with the whole refusal, so the same refusal must not arrive again as a
/// notice. A launch reply that doesn't carry it leaves the notice queued.
#[tokio::test]
async fn background_runon_refusal_in_the_launch_reply_is_not_repeated_as_a_notice() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("project");
    git_fixture(&project);
    let storage = temp.path().join("storage");
    fs::create_dir(&storage).unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(project.clone()),
            storage_dir: Some(storage),
            experimental_bash_background: true,
            remote_exec: crate::config::RemoteExecConfig {
                enabled: true,
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let daemon = return_daemon("failed-missing").await;
    let spawned = handle_with_policy(
        &ctx,
        Some(launch(daemon.connection().clone())),
        serde_json::json!({
            "command": "echo changed > tracked.txt",
            "workdir": project,
            "runon": "linux",
            "background": true,
            "compressed": false,
        }),
    );
    let task_id = spawned.data["task_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no task: {spawned:?}"))
        .to_owned();
    let registry = ctx.bash_background();
    wait_for("the refusal must be queued as a completion", || {
        registry
            .has_completions_for_session(Some("session"))
            .then_some(())
    })
    .await;

    // The task was refused after this reply was built: the notice is news.
    let mut live = crate::protocol::Response::success(
        "launch",
        serde_json::json!({"task_id": task_id, "status": "starting", "output": "started"}),
    );
    let mut text = "started".to_owned();
    crate::response_finalize::finalize_tool_response(
        &mut live, &mut text, &ctx, "session", "bash", false,
    );
    assert!(registry.has_completions_for_session(Some("session")));

    let snapshot = registry
        .observed_status(&task_id, "session", 8192)
        .expect("the refused task");
    let now = std::time::Instant::now();
    let BashStep::Done(mut reply) = decide_bash_step(snapshot, now, false, false, now, "launch")
    else {
        panic!("a refused task has a final reply");
    };
    assert!(!reply.success, "{reply:?}");
    let mut text = reply.data["message"].as_str().unwrap().to_owned();
    assert!(text.contains("tracked.txt"), "{text}");
    crate::response_finalize::finalize_tool_response(
        &mut reply, &mut text, &ctx, "session", "bash", false,
    );
    let queued: Vec<_> = registry
        .drain_completions()
        .into_iter()
        .filter(|completion| completion.task_id == task_id)
        .map(|completion| completion.output_preview)
        .collect();
    assert!(
        queued.is_empty(),
        "the caller already has the refusal, and it is queued again: {queued:?}"
    );
}

thread_local! {
    static RUNNING_RECORD_WRITES: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// The disk is full from the second write of the task's record on. The first
/// one is what makes the task known to AFT.
fn full_after_the_first_record_write() -> std::io::Result<()> {
    let writes = RUNNING_RECORD_WRITES.with(|count| count.replace(count.get() + 1));
    if writes == 0 {
        Ok(())
    } else {
        Err(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "No space left on device",
        ))
    }
}

/// A launch that fails after its task was registered must end that task, not
/// leave it listed as running with nothing working on it.
#[tokio::test]
async fn runon_launch_failing_on_a_full_disk_leaves_no_running_task() {
    use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};
    let dir = tempfile::tempdir().unwrap();
    let ctx = restarted_context(dir.path());
    let daemon = return_daemon("failed-missing").await;
    RUNNING_RECORD_WRITES.with(|count| count.set(0));
    let reply = with_task_io_fault(
        TaskIoFault::RunningHook(full_after_the_first_record_write),
        || {
            handle_with_policy(
                &ctx,
                Some(launch(daemon.connection().clone())),
                serde_json::json!({
                    "command": "uname -s", "runon": "linux",
                }),
            )
        },
    );
    assert!(
        RUNNING_RECORD_WRITES.with(std::cell::Cell::get) > 1,
        "the disk never filled up: {reply:?}"
    );
    let registry = ctx.bash_background();
    let tasks = registry.list(8192);
    assert_eq!(tasks.len(), 1, "{reply:?}");
    assert_eq!(
        tasks[0].info.status,
        crate::bash_background::BgTaskStatus::Failed,
        "{reply:?} {:?}",
        tasks[0]
    );
    let refusal = tasks[0].remote_refusal.as_ref().expect("a refusal");
    assert!(
        refusal.message.contains(
            "runon refused: remote execution is unavailable; command did not run: No space left on device"
        ),
        "{refusal:?}"
    );
    assert!(exec_runs(&daemon).is_empty());
}

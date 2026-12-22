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

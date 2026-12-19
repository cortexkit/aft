//! A foreground command can finish, and have its exit routed with the notice
//! suppressed (its reply was going to carry the result), just before the call
//! hands it to the background. Each hand-off path must then queue exactly one
//! completion notice, since its reply tells the agent one will arrive.

use aft_engine::test_bridge::bash_remote::{registry_support as test_support, BgTask};
use std::sync::Arc;

fn finished_and_routed_fixture() -> (tempfile::TempDir, crate::context::AppContext, Arc<BgTask>) {
    let (dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
    test_support::mark_fixture_terminal(&task);
    test_support::publish_fixture_terminal(ctx.bash_background(), &task);
    assert!(
        ctx.bash_background()
            .drain_completions_for_session(Some(task.session_id()))
            .is_empty(),
        "a foreground exit queues no notice before promotion"
    );
    (dir, ctx, task)
}

fn queued_notices(ctx: &crate::context::AppContext, session_id: &str) -> usize {
    ctx.bash_background()
        .drain_completions_for_session(Some(session_id))
        .len()
}

#[test]
fn wait_mode_detach_of_finished_task_queues_its_completion() {
    let (_dir, ctx, task) = finished_and_routed_fixture();
    let response = crate::commands::bash_orchestrate::detach_wait_mode_bash(
        &ctx,
        task.task_id(),
        task.session_id(),
        "detach-finished",
        false,
        true,
        crate::bash_background::BashHintNames::CATALOG,
    );
    assert!(response.success, "detach failed: {:?}", response.data);
    assert_eq!(queued_notices(&ctx, task.session_id()), 1);
}

#[test]
fn wait_window_promotion_of_finished_task_queues_its_completion() {
    let (_dir, ctx, task) = finished_and_routed_fixture();
    let response = crate::commands::bash_orchestrate::promote_bash(
        &ctx,
        task.task_id(),
        task.session_id(),
        None,
        30_000,
        "promote-finished",
        crate::commands::bash_orchestrate::WaitLimitCaller::Primary,
        true,
        false,
        crate::bash_background::BashHintNames::CATALOG,
    );
    assert!(response.success, "promotion failed: {:?}", response.data);
    assert_eq!(queued_notices(&ctx, task.session_id()), 1);
}

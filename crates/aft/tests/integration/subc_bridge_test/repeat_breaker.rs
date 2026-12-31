use std::time::Duration;

use aft::context::AppContext;
use aft::protocol::{RawRequest, Response};
use serde_json::json;
use tokio::time::Instant;

use super::super::repeat_breaker_test as fixture;
use super::personal::{approved_tool, bind_chat_configured, CH};
use super::{
    bridge_executor_config, open_fake_daemon_session, remove_test_env, run_subc_bridge_test_inner,
    send_connection_goodbye, tool_result_is_error, tool_result_text, FakeDaemonInput,
    FakeDaemonSession,
};

pub(super) fn run_personal_bash_answer_paths() {
    // Keep the production wait window so an executor admission delay does
    // not cut a tool call short before it reaches the branch under test.
    run_subc_bridge_test_inner(
        "subc_bridge_repeat_breaker_steers_rewritten_and_finished_personal_bash",
        Duration::from_secs(180),
        || vec![remove_test_env("AFT_TEST_FOREGROUND_WAIT_MS")],
        drive_bash_repeat_breaker_daemon,
        |_, _, _| {},
        false,
        None,
        bash_repeat_dispatch,
        bridge_executor_config(),
        None,
        // A native sandbox owns execution and bypasses in-process rewrite.
        // The temporary user's settings must allow the rewrite branch here.
        Some(r#"{"sandbox":{"profile":{"head":"off"}}}"#),
        None,
    );
}

fn bash_repeat_dispatch(req: RawRequest, ctx: &AppContext) -> Response {
    match req.command.as_str() {
        "configure" => aft::commands::configure::handle_configure(&req, ctx),
        "bash" => aft::commands::bash::handle(&req, ctx),
        other => Response::error(
            req.id,
            "unexpected_command",
            format!("unexpected bash repeat command: {other}"),
        ),
    }
}

/// A repeated personal Bash call gets inline steering on both the rewrite
/// and foreground-finish paths. Personal shells do not hand back tasks on a timer.
async fn drive_bash_repeat_breaker_daemon(input: FakeDaemonInput) {
    let FakeDaemonSession {
        mut stream,
        root1,
        executor,
        ..
    } = open_fake_daemon_session(input).await;
    fixture::write_rewritten_grep_fixture(&root1);
    bind_chat_configured(
        &mut stream,
        &root1,
        CH,
        10,
        "opencode",
        "head",
        "repeat-breaker-bash-session",
        json!({
            "bash": { "rewrite": true },
            "indexes": { "trigram": false, "semantic": false, "callgraph": false },
        }),
    )
    .await;
    let root_id =
        aft::path_identity::ProjectRootId::from_path(&root1).expect("repeat fixture root");
    let context = executor
        .actor_context(&root_id)
        .expect("repeat fixture actor");
    context
        .wait_for_database_settled(Instant::now().into_std() + Duration::from_secs(30))
        .await;
    assert!(
        context.db().is_some(),
        "personal repeat calls need the call ledger"
    );
    fixture::shorten_repeat_span(&executor, &root1);

    let mut rewritten = Vec::new();
    let mut finished = Vec::new();
    let mut third_round_after = None;

    for (index, description) in fixture::DESCRIPTIONS.into_iter().enumerate() {
        if index == 2 {
            tokio::time::sleep_until(third_round_after.expect("first round finished")).await;
        }
        let frame = approved_tool(
            &mut stream,
            900 + index as u64,
            "bash",
            fixture::rewritten_bash_grep_arguments(description),
        )
        .await;
        let text = tool_result_text(&frame);
        assert!(!tool_result_is_error(&frame), "rewritten: {text}");
        fixture::assert_answered_by_rewrite(&text);
        rewritten.push(text);

        let frame = approved_tool(
            &mut stream,
            910 + index as u64,
            "bash",
            json!({
                "command": format!("printf '{}\\n'", fixture::FINISHED_MARKER),
                "description": description,
                "wait": true,
            }),
        )
        .await;
        let text = tool_result_text(&frame);
        assert!(!tool_result_is_error(&frame), "finished: {text}");
        fixture::assert_finished_in_foreground(&text);
        finished.push(text);
        if index == 0 {
            // The first replies have all been observed by this point, and the
            // second round can use part of the span that the breaker requires
            // between the first and the third observation.
            third_round_after = Some(Instant::now() + fixture::REPEAT_SPAN);
        }
    }

    fixture::assert_transport_repeat_sequence(&rewritten);
    fixture::assert_third_call_steers("foreground-finished bash", &finished, true);
    send_connection_goodbye(&mut stream).await;
}

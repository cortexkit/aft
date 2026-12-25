use std::time::Duration;

use aft::context::AppContext;
use aft::protocol::{RawRequest, Response};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::test_helpers::{hold_bash_until_release_command, ReleaseOnDrop};

use super::super::repeat_breaker_test as fixture;
use super::{
    assert_bg_completion_matching, assert_tool_success, bridge_executor_config, call_tool_response,
    expect_route_bind_ack, open_fake_daemon_session, remove_test_env, run_subc_bridge_test_inner,
    send_connection_goodbye, send_route_bind_with_session_and_doc, wait_for_path_event,
    FakeDaemonInput, FakeDaemonSession,
};

const PROMOTED_DONE: &str = "repeat-native-promoted";

pub(super) fn run_bash_answer_paths() {
    // Production mode applies the route bind's config document, which enables
    // bash rewriting. Keep the production foreground window: a 4 s override
    // also cuts executor admission short, even for calls that never promote.
    run_subc_bridge_test_inner(
        "subc_bridge_repeat_breaker_steers_bash_on_every_answer_path",
        Duration::from_secs(180),
        || vec![remove_test_env("AFT_TEST_FOREGROUND_WAIT_MS")],
        drive_bash_repeat_breaker_daemon,
        |_, _, _| {},
        false,
        None,
        bash_repeat_dispatch,
        bridge_executor_config(),
        None,
        None,
        None,
    );
}

fn bash_repeat_dispatch(req: RawRequest, ctx: &AppContext) -> Response {
    match req.command.as_str() {
        "configure" => aft::commands::configure::handle_configure(&req, ctx),
        "bash" => aft::commands::bash::handle(&req, ctx),
        "bash_drain_completions" => aft::commands::bash_drain_completions::handle(&req, ctx),
        other => Response::error(
            req.id,
            "unexpected_command",
            format!("unexpected bash repeat command: {other}"),
        ),
    }
}

/// Subc answers bash on its own deferred path rather than through the shared
/// tool-call runner. A model repeating one bash command must be steered on the
/// third call whichever way the path answers it: at once by the rewrite, by the
/// foreground wait when the command finishes, or by promoting a command that
/// outlives the wait.
async fn drive_bash_repeat_breaker_daemon(input: FakeDaemonInput) {
    let FakeDaemonSession {
        mut stream,
        root1,
        executor,
        ..
    } = open_fake_daemon_session(input).await;
    fixture::write_rewritten_grep_fixture(&root1);
    send_route_bind_with_session_and_doc(
        &mut stream,
        1,
        10,
        &root1,
        "repeat-breaker-bash-session",
        json!({
            "bash": { "rewrite": true },
            "indexes": { "trigram": false, "semantic": false, "callgraph": false },
        }),
    )
    .await;
    expect_route_bind_ack(&mut stream, 10).await;
    fixture::shorten_repeat_span(&executor, &root1);

    let gate = tempfile::tempdir().expect("repeat promotion gate");
    let started = gate.path().join("started");
    let release = gate.path().join("release");
    let _release_on_drop = ReleaseOnDrop::new(release.clone());
    let hold_command = hold_bash_until_release_command(&started, &release, PROMOTED_DONE);
    let mut rewritten = Vec::new();
    let mut finished = Vec::new();
    let mut promoted = Vec::new();
    let mut third_round_after = None;

    for (index, description) in fixture::DESCRIPTIONS.into_iter().enumerate() {
        if index == 2 {
            tokio::time::sleep_until(third_round_after.expect("first round finished")).await;
        }
        for (offset, kind, arguments) in [
            (
                0,
                "rewritten",
                fixture::rewritten_bash_grep_arguments(description),
            ),
            (
                10,
                "finished",
                fixture::finished_bash_arguments(description),
            ),
            (
                20,
                "promoted",
                json!({
                    "command": hold_command,
                    "description": description,
                    "compressed": false,
                    "timeout": 120_000,
                }),
            ),
        ] {
            let corr = 900 + offset + index as u64;
            let response =
                call_tool_response(&mut stream, 1, corr, "bash", arguments, "repeated bash").await;
            assert_tool_success(&response, kind);
            let text = response["text"]
                .as_str()
                .expect("bash reply text")
                .to_string();
            let task_id = match kind {
                "rewritten" => {
                    fixture::assert_answered_by_rewrite(&text);
                    rewritten.push(text);
                    None
                }
                "finished" => {
                    fixture::assert_finished_in_foreground(&text);
                    finished.push(text);
                    None
                }
                _ => {
                    fixture::assert_promoted(&text);
                    promoted.push(text);
                    // The shell cannot complete before the promotion reply.
                    wait_for_path_event(&started, "promoted repeat command start").await;
                    std::fs::write(&release, b"release").expect("release promoted repeat command");
                    Some(response["task_id"].as_str().expect("promoted task id"))
                }
            };
            drain_after_call(&mut stream, corr * 1_000, task_id).await;
            if task_id.is_some() {
                // Reuse the same shell command in every round, with a fresh gate.
                std::fs::remove_file(&started).expect("reset promotion start marker");
                std::fs::remove_file(&release).expect("reset promotion release file");
            }
        }
        if index == 0 {
            // The first replies have all been observed by this point, and the
            // second round can use part of the span that the breaker requires
            // between the first and the third observation.
            third_round_after = Some(Instant::now() + fixture::REPEAT_SPAN);
        }
    }

    fixture::assert_transport_repeat_sequence(&rewritten);
    fixture::assert_third_call_steers("foreground-finished bash", &finished, true);
    // Each promotion names a new task, so the output drifts.
    fixture::assert_third_call_steers("promoted bash", &promoted, false);
    send_connection_goodbye(&mut stream).await;
}

async fn drain_after_call(stream: &mut TcpStream, mut corr: u64, task_id: Option<&str>) {
    // The plugin drains after every tool call on this route. The breaker must
    // not count this plumbing, even if a background completion isn't ready yet.
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let response = call_tool_response(
            stream,
            1,
            corr,
            "bash_drain_completions",
            json!({}),
            "repeat breaker completion drain",
        )
        .await;
        assert_tool_success(&response, "repeat breaker completion drain");
        let Some(task_id) = task_id else { return };
        if response["bg_completions"]
            .as_array()
            .expect("completion array")
            .iter()
            .any(|completion| completion["task_id"].as_str() == Some(task_id))
        {
            assert_bg_completion_matching(&response, task_id, PROMOTED_DONE);
            return;
        }
        assert!(
            Instant::now() < deadline,
            "no completion for promoted task {task_id}"
        );
        corr += 1;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

use std::time::Duration;

use aft::context::AppContext;
use aft::protocol::{RawRequest, Response};
use serde_json::json;
use tokio::time::Instant;

use crate::test_helpers::ReleaseOnDrop;

use super::super::repeat_breaker_test as fixture;
use super::call_yield_test::{bind_personal, hand_back_personal_bash, held_command};
use super::personal::{approved_tool, CH};
use super::{
    bridge_executor_config, open_fake_daemon_session, remove_test_env, run_subc_bridge_test_inner,
    send_connection_goodbye, tool_result_is_error, tool_result_text, write_bind_project_config,
    FakeDaemonInput, FakeDaemonSession,
};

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

/// Subc answers bash on its own deferred path rather than through the shared
/// tool-call runner. A model repeating one bash command must be steered on the
/// third call whichever way the path answers it: at once by the rewrite, by the
/// foreground wait when the command finishes, or by handing back a task after
/// an urgent message. Personal shells do not hand back tasks on a timer.
async fn drive_bash_repeat_breaker_daemon(input: FakeDaemonInput) {
    let FakeDaemonSession {
        mut stream,
        root1,
        executor,
        ..
    } = open_fake_daemon_session(input).await;
    fixture::write_rewritten_grep_fixture(&root1);
    write_bind_project_config(
        &root1,
        &json!({
            "bash": { "rewrite": true },
            "indexes": { "trigram": false, "semantic": false, "callgraph": false },
        }),
    );
    bind_personal(
        &mut stream,
        &root1,
        CH,
        "opencode",
        "repeat-breaker-bash-session",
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

    let gate = tempfile::tempdir_in(&root1).expect("repeat hand-back gate");
    let started = gate.path().join("started");
    let release = gate.path().join("release");
    let _release_on_drop = ReleaseOnDrop::new(release.clone());
    let hold_command = held_command(&started, &release);
    let mut rewritten = Vec::new();
    let mut finished = Vec::new();
    let mut handed_back = Vec::new();
    let mut third_round_after = None;

    for (index, description) in fixture::DESCRIPTIONS.into_iter().enumerate() {
        if index == 2 {
            tokio::time::sleep_until(third_round_after.expect("first round finished")).await;
        }
        // The personal catalog uses `wait` to request foreground completion.
        let finished_arguments = json!({
            "command": format!("printf '{}\\n'", fixture::FINISHED_MARKER),
            "description": description,
            "wait": true,
        });
        for (offset, kind, arguments) in [
            (
                0,
                "rewritten",
                fixture::rewritten_bash_grep_arguments(description),
            ),
            (10, "finished", finished_arguments),
            (
                20,
                "hand-back",
                json!({
                    "command": hold_command,
                    "description": description,
                    "compressed": false,
                    "timeout": 120_000,
                }),
            ),
        ] {
            let corr = 900 + offset + index as u64;
            let frame = if kind == "hand-back" {
                let key = format!("repeat-hand-back-{corr}");
                hand_back_personal_bash(&mut stream, CH, corr, &key, arguments, &started).await
            } else {
                approved_tool(&mut stream, corr, "bash", arguments).await
            };
            let text = tool_result_text(&frame);
            assert!(!tool_result_is_error(&frame), "{kind}: {text}");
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
                    assert!(
                        text.contains("Detached because a message arrived."),
                        "{text}"
                    );
                    let (_, suffix) = text.split_once("running in background as ").unwrap();
                    let task = suffix
                        .split(|c: char| c == '.' || c.is_whitespace())
                        .next()
                        .unwrap()
                        .to_owned();
                    assert!(task.starts_with("bash-"), "{text}");
                    handed_back.push(text);
                    // The shell cannot complete before the hand-back reply.
                    std::fs::write(&release, b"release").expect("release handed-back shell");
                    Some(task)
                }
            };
            if let Some(task_id) = task_id {
                let completion = approved_tool(
                    &mut stream,
                    corr * 1_000,
                    "bash_watch",
                    json!({"taskId":task_id,"timeoutMs":30000}),
                )
                .await;
                let text = tool_result_text(&completion);
                assert!(!tool_result_is_error(&completion), "{task_id}: {text}");
                assert!(text.contains("released"), "{task_id}: {text}");
                // Reuse the same shell command in every round, with a fresh gate.
                std::fs::remove_file(&started).expect("reset shell start marker");
                std::fs::remove_file(&release).expect("reset shell release file");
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
    // Each hand-back names a new task, so the output drifts.
    fixture::assert_third_call_steers("handed-back bash", &handed_back, false);
    send_connection_goodbye(&mut stream).await;
}

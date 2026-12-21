use std::time::Duration;

use aft::context::AppContext;
use aft::protocol::{RawRequest, Response};
use serde_json::json;
use tokio::net::TcpStream;
use tokio::time::Instant;

use crate::test_helpers::{hold_bash_until_release_command, ReleaseOnDrop};

use super::super::repeat_breaker_test as fixture;
use super::{
    assert_bg_completion_matching, assert_tool_success, bind_route_with_principal,
    bridge_executor_config, call_tool_response, call_untrusted_tool_text,
    expect_bash_elicitation_request, expect_route_bind_ack, open_fake_daemon_session,
    read_frame_timeout, remove_test_env, run_subc_bridge_test_inner, send_bash_elicitation_reply,
    send_connection_goodbye, send_route_bind_with_session_and_doc, send_tool_call,
    subc_mcp_principal, touch_command, untrusted_tool_response_text, wait_for_path_event,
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
        "outline" => aft::commands::outline::handle_outline(&req, ctx),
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
        mut stream, root1, ..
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
            // The breaker requires 30 seconds from first to third observation.
            // The first replies have all been observed by this point, and the
            // second round can use part of that interval.
            third_round_after = Some(Instant::now() + Duration::from_secs(30));
        }
    }

    fixture::assert_transport_repeat_sequence(&rewritten);
    fixture::assert_third_call_steers("foreground-finished bash", &finished, true);
    // Each promotion names a new task, so the output drifts.
    fixture::assert_third_call_steers("promoted bash", &promoted, false);
    send_connection_goodbye(&mut stream).await;
}

#[test]
fn subc_bridge_repeat_breaker_steers_daemon_shell_denials() {
    run_subc_bridge_test_inner(
        "subc_bridge_repeat_breaker_steers_daemon_shell_denials",
        Duration::from_secs(180),
        Vec::new,
        drive_daemon_shell_denials,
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

/// Real daemon shell denial paths — both untrusted bash without elicitation
/// capability (`bash_denied_untrusted_response`) and untrusted bash declined
/// via reverse elicitation — must record each terminal refusal in the repeat
/// breaker and steer the model on the 3rd repeated denial past 30s.
async fn drive_daemon_shell_denials(input: FakeDaemonInput) {
    let FakeDaemonSession {
        mut stream, root1, ..
    } = open_fake_daemon_session(input).await;

    // Channel 1: untrusted MCP bind without elicitation capability -> immediate
    // daemon shell denial (`bash_denied_untrusted_response`).
    bind_route_with_principal(
        &mut stream,
        1,
        101,
        &root1,
        "opencode",
        "daemon-no-elicit-deny-session",
        Some(subc_mcp_principal()),
    )
    .await;

    // Channel 2: untrusted bind with elicitation capability (non-runner harness
    // so repeat reminders append to tool text rather than routing through a
    // runner notice sink) -> reverse elicitation declined by consumer.
    {
        let mut bind = serde_json::to_value(super::ModuleControlRequest::RouteBind {
            route_channel: 2,
            epoch: 1,
            target: subc_protocol::RouteTarget::ToolProvider {
                module_id: "aft".to_string(),
            },
            identity: subc_protocol::BindIdentity::new(
                "opencode".to_string(),
                "daemon-elicit-deny-session".to_string(),
            ),
            principal: Some(subc_mcp_principal()),
            consumer_capabilities: Some(vec!["elicitation".to_string()]),
            admission_facts: Default::default(),
            scope: None,
            role_versions: None,
            call_mode: None,
        })
        .unwrap();
        bind["identity"]["project_root"] = serde_json::json!(root1.to_path_buf());
        super::send_frame(
            &mut stream,
            subc_protocol::Frame::build(
                subc_protocol::FrameType::Request,
                super::control_flags(),
                0,
                0,
                102,
                serde_json::to_vec(&bind).expect("route bind body"),
            )
            .expect("route bind frame"),
        )
        .await;
        expect_route_bind_ack(&mut stream, 102).await;
    }

    // Channel 3: untrusted bind with elicitation capability for verifying
    // (a) explicit MCP `{"action": "cancel"}` does NOT count as a repeat
    //     refusal, and
    // (b) a multi-round outside-path elicitation (`aft_search` on a file inside
    //     a separate outside git repo -> round 1 file grant approved, round 2
    //     search-root grant declined) counts as a terminal refusal and steers
    //     on the 3rd repeated refusal.
    {
        let mut bind = serde_json::to_value(super::ModuleControlRequest::RouteBind {
            route_channel: 3,
            epoch: 1,
            target: subc_protocol::RouteTarget::ToolProvider {
                module_id: "aft".to_string(),
            },
            identity: subc_protocol::BindIdentity::new(
                "opencode".to_string(),
                "daemon-elicit-cancel-and-round2-session".to_string(),
            ),
            principal: Some(subc_mcp_principal()),
            consumer_capabilities: Some(vec!["elicitation".to_string()]),
            admission_facts: Default::default(),
            scope: None,
            role_versions: None,
            call_mode: None,
        })
        .unwrap();
        bind["identity"]["project_root"] = serde_json::json!(root1.to_path_buf());
        super::send_frame(
            &mut stream,
            subc_protocol::Frame::build(
                subc_protocol::FrameType::Request,
                super::control_flags(),
                0,
                0,
                103,
                serde_json::to_vec(&bind).expect("route bind body"),
            )
            .expect("route bind frame"),
        )
        .await;
        expect_route_bind_ack(&mut stream, 103).await;
    }

    // Two separate outside directories outside system TMPDIR (since TMPDIR is
    // allowed by default) so a multi-target `outline` asks in two distinct
    // rounds: round 1 asks for outside-a, round 2 asks for outside-b.
    let outside_dir =
        tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR")).expect("outside outline tempdir");
    let outside_a = outside_dir.path().join("outside-a");
    let outside_b = outside_dir.path().join("outside-b");
    std::fs::create_dir_all(&outside_a).expect("create outside-a");
    std::fs::create_dir_all(&outside_b).expect("create outside-b");
    let outside_file_a = outside_a.join("alpha.rs");
    let outside_file_b = outside_b.join("beta.rs");
    std::fs::write(&outside_file_a, "pub fn alpha() {}\n").expect("write alpha");
    std::fs::write(&outside_file_b, "pub fn beta() {}\n").expect("write beta");

    let denied_file_1 = root1.join("daemon-deny-no-elicit.txt");
    let denied_file_2 = root1.join("daemon-deny-elicit.txt");
    let cancelled_file = root1.join("daemon-cancel-elicit.txt");
    let cmd_no_elicit = touch_command(&denied_file_1);
    let cmd_elicit = touch_command(&denied_file_2);
    let cmd_cancel = touch_command(&cancelled_file);

    let mut no_elicit_texts = Vec::new();
    let mut elicit_texts = Vec::new();
    let mut cancel_texts = Vec::new();
    let mut round2_deny_texts = Vec::new();
    let mut third_round_after = None;

    for idx in 0..3_u64 {
        if idx == 2 {
            tokio::time::sleep_until(third_round_after.expect("first round finished")).await;
        }

        // 1) Immediate untrusted shell denial.
        let (text1, is_error1) = call_untrusted_tool_text(
            &mut stream,
            1,
            200 + idx,
            "bash",
            json!({ "command": cmd_no_elicit, "compressed": false }),
            "untrusted no-elicitation bash denial",
        )
        .await;
        assert!(is_error1, "no-elicitation bash must fail: {text1:?}");
        assert!(!denied_file_1.exists(), "denied bash must not run");
        no_elicit_texts.push(text1);

        // 2) Reverse-elicitation shell denial.
        let corr2 = 300 + idx;
        send_tool_call(
            &mut stream,
            2,
            corr2,
            "bash",
            json!({ "command": cmd_elicit, "compressed": false }),
        )
        .await;
        let (ask_corr, _) = expect_bash_elicitation_request(&mut stream, 2, "touch").await;
        send_bash_elicitation_reply(&mut stream, 2, ask_corr, json!({ "action": "decline" })).await;
        let frame2 = read_frame_timeout(&mut stream, "declined elicitation bash reply").await;
        assert_eq!(frame2.header.channel, 2);
        assert_eq!(frame2.header.corr, corr2);
        let (text2, is_error2) = untrusted_tool_response_text(&frame2);
        assert!(is_error2, "declined elicitation bash must fail: {text2:?}");
        assert!(!denied_file_2.exists(), "declined bash must not run");
        elicit_texts.push(text2);

        // 3) Reverse-elicitation explicit cancel (`{"action": "cancel"}`) must
        //    NOT count as a repeat refusal even across 3 calls past 30s.
        let corr3 = 400 + idx;
        send_tool_call(
            &mut stream,
            3,
            corr3,
            "bash",
            json!({ "command": cmd_cancel, "compressed": false }),
        )
        .await;
        let (cancel_ask_corr, _) = expect_bash_elicitation_request(&mut stream, 3, "touch").await;
        send_bash_elicitation_reply(
            &mut stream,
            3,
            cancel_ask_corr,
            json!({ "action": "cancel" }),
        )
        .await;
        let frame3 = read_frame_timeout(&mut stream, "cancelled elicitation bash reply").await;
        assert_eq!(frame3.header.channel, 3);
        assert_eq!(frame3.header.corr, corr3);
        let (text3, is_error3) = untrusted_tool_response_text(&frame3);
        assert!(is_error3, "cancelled elicitation bash must fail: {text3:?}");
        assert!(!cancelled_file.exists(), "cancelled bash must not run");
        cancel_texts.push(text3);

        // 4) Two-stage daemon elicitation: approve round 1 (`outside-a/alpha.rs`),
        //    decline round 2 (`outside-b/beta.rs`). Must count as 1 terminal
        //    refusal per logical call and steer on the 3rd call.
        let corr4 = 500 + idx;
        send_tool_call(
            &mut stream,
            3,
            corr4,
            "outline",
            json!({ "target": [outside_file_a, outside_file_b] }),
        )
        .await;
        let ask1 = read_frame_timeout(&mut stream, "round-1 outside outline elicitation").await;
        assert_eq!(
            ask1.header.ty,
            subc_protocol::FrameType::Request,
            "expected round-1 elicitation request, got {:?}",
            String::from_utf8_lossy(&ask1.body)
        );
        assert_eq!(ask1.header.channel, 3);
        send_bash_elicitation_reply(
            &mut stream,
            3,
            ask1.header.corr,
            json!({ "decision": "allow" }),
        )
        .await;
        let ask2 = read_frame_timeout(&mut stream, "round-2 outside outline elicitation").await;
        assert_eq!(
            ask2.header.ty,
            subc_protocol::FrameType::Request,
            "expected round-2 elicitation request, got {:?}",
            String::from_utf8_lossy(&ask2.body)
        );
        assert_eq!(ask2.header.channel, 3);
        send_bash_elicitation_reply(
            &mut stream,
            3,
            ask2.header.corr,
            json!({ "action": "decline" }),
        )
        .await;
        let frame4 = read_frame_timeout(&mut stream, "round-2 declined outline reply").await;
        assert_eq!(frame4.header.channel, 3);
        assert_eq!(frame4.header.corr, corr4);
        let (text4, is_error4) = untrusted_tool_response_text(&frame4);
        assert!(is_error4, "round-2 declined outline must fail: {text4:?}");
        round2_deny_texts.push(text4);

        if idx == 0 {
            third_round_after = Some(Instant::now() + Duration::from_secs(31));
        }
    }

    fixture::assert_third_call_steers(
        "daemon untrusted bash without elicitation",
        &no_elicit_texts,
        true,
    );
    fixture::assert_third_call_steers(
        "daemon reverse-elicitation bash decline",
        &elicit_texts,
        true,
    );
    for (idx, text) in cancel_texts.iter().enumerate() {
        assert!(
            !text.contains("same tool call") && !text.contains("You ran this"),
            "explicit cancel call {} must not trigger repeat steering: {text:?}",
            idx + 1
        );
    }
    fixture::assert_third_call_steers(
        "daemon two-round elicitation (round 1 allow, round 2 decline)",
        &round2_deny_texts,
        true,
    );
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

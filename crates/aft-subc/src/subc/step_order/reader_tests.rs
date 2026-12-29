use super::build_job::READER_MAX_WAIT;
use super::tests::{admit, identity, only_wait_log, poll_ready};
use super::*;
use serde_json::json;
use std::task::Poll;
use tokio::time::advance;

fn start_command(order: &StepOrder, owner: &RouteIdentity) {
    assert!(matches!(
        admit(
            order,
            owner,
            1,
            "bash",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![]),
        ),
        Admission::Ready(_)
    ));
    order.shell_started(route_key(1, 1), 1, false, "bash-1");
}

fn follower(order: &StepOrder, owner: &RouteIdentity, corr: u64, name: &str, args: Value) {
    assert!(
        matches!(
            admit(
                order,
                owner,
                corr,
                name,
                args,
                CallStep::new("msg", (corr - 1) as u32, vec![0], vec![]),
            ),
            Admission::Wait
        ),
        "{name} #{corr} did not wait"
    );
}

#[tokio::test(start_paused = true)]
async fn file_read_and_grep_see_the_file_from_a_four_second_command() {
    use crate::run_tool_call::{run_tool_call, ToolCallContext, ToolCallOutcome};
    use crate::subc::test_support;

    let order = StepOrder::default();
    let (dir, root) = test_support::test_root("step-order-reader");
    let mut owner = test_support::route_identity(&root, "runner");
    Arc::get_mut(&mut owner.0).unwrap().role = RouteRole::ToolProviderV1;
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.as_path().into()),
            storage_dir: Some(dir.path().join("storage")),
            ..Default::default()
        },
    );
    let path = root.as_path().join("output.txt");
    start_command(&order, &owner);
    follower(&order, &owner, 2, "read", json!({"path":"output.txt"}));
    follower(
        &order,
        &owner,
        3,
        "grep",
        json!({"path":"output.txt", "pattern":"command-result"}),
    );

    // The test supplies the command's write at completion, independently of the gate.
    advance(Duration::from_secs(2)).await;
    assert!(poll_ready(&order).is_pending());
    advance(Duration::from_secs(2)).await;
    assert!(poll_ready(&order).is_pending());
    std::fs::write(&path, "command-result\n").unwrap();
    order.terminal_reply(route_key(1, 1), 1);

    let mut seen = BTreeSet::new();
    for _ in 0..2 {
        let frame = tokio::time::timeout(Duration::from_millis(1), order.next_ready())
            .await
            .expect("reply did not release its waiting reader");
        assert_eq!(frame.phase_trace.step_wait(), Duration::from_secs(4));
        let body = frame.body().unwrap();
        let name = body["name"].as_str().unwrap();
        let args = body["arguments"].clone();
        let format =
            crate::subc_format::FormatContext::from_tool_call(name, &args, &owner.project_root);
        let call = ToolCallContext {
            project_root: owner.project_root.clone(),
            request_id: format!("test-{name}"),
            session_id: Some(owner.session.clone()),
            ..Default::default()
        };
        let ToolCallOutcome::Unary(result) = run_tool_call(
            name,
            args,
            &format,
            &call,
            &ctx,
            &|req, ctx| match req.command.as_str() {
                "read" => crate::commands::read::handle_read(&req, ctx),
                "grep" => crate::commands::grep::handle_grep(&req, ctx),
                other => panic!("unexpected dispatch: {other}"),
            },
            None,
            None,
        );
        assert!(result.response.success, "{:?}", result.response);
        if name == "grep" {
            assert_eq!(result.response.data["total_matches"], 1);
        }
        assert!(
            result.text.contains("command-result"),
            "{name}: {}",
            result.text
        );
        seen.insert(name.to_owned());
    }
    assert_eq!(seen, BTreeSet::from(["grep".into(), "read".into()]));
}

#[tokio::test(start_paused = true)]
async fn a_reader_still_has_a_two_second_limit_for_a_missing_call() {
    let order = StepOrder::default();
    follower(&order, &identity("runner"), 2, "read", json!({}));
    advance(Duration::from_millis(1999)).await;
    assert!(poll_ready(&order).is_pending());
    advance(Duration::from_millis(1)).await;
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    assert!(only_wait_log().contains("waited_ms=2000 release=missing_earlier"));
}

#[tokio::test(start_paused = true)]
async fn closed_route_reader_waits_past_the_fallback_for_a_tracked_command() {
    use crate::bash_background::CommandEnd;

    let order = StepOrder::default();
    let owner = identity("runner");
    let route = route_key(1, 1);
    start_command(&order, &owner);
    let (end, completion) = tokio::sync::watch::channel(CommandEnd::Pending);
    order.shell_completion(route, 1, completion);
    order.close_route(route).unwrap();

    // Keep the command's position even if the new route does not send its
    // read until after the ordinary retention period.
    advance(RECENT_IDLE + MAX_WAIT).await;
    assert!(poll_ready(&order).is_pending());
    follower(&order, &owner, 2, "read", json!({}));
    order.terminal_reply(route, 1);
    assert!(poll_ready(&order).is_pending());
    end.send_replace(CommandEnd::Finished);
    drop(end);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn closed_route_reader_uses_the_retention_bound_when_the_command_fate_is_unknown() {
    use crate::bash_background::CommandEnd;

    for unconfirmed in [false, true] {
        let order = StepOrder::default();
        let owner = identity("runner");
        let route = route_key(1, 1);
        start_command(&order, &owner);
        let (end, completion) = tokio::sync::watch::channel(CommandEnd::Pending);
        if unconfirmed {
            order.shell_completion(route, 1, completion);
        }
        order.close_route(route).unwrap();
        follower(&order, &owner, 2, "read", json!({}));
        advance(MAX_WAIT).await;
        if unconfirmed {
            end.send_replace(CommandEnd::Unconfirmed);
        }
        let remaining = RECENT_IDLE - MAX_WAIT;
        assert!(
            tokio::time::timeout(remaining - Duration::from_millis(1), order.next_ready())
                .await
                .is_err()
        );
        let ready = tokio::time::timeout(Duration::from_millis(2), order.next_ready())
            .await
            .unwrap();
        assert_eq!(ready.frame.header.corr, 2);
    }
}

#[tokio::test(start_paused = true)]
async fn closed_route_reader_can_start_at_once_if_the_command_already_ended() {
    use crate::bash_background::CommandEnd;

    for had_task in [false, true] {
        let order = StepOrder::default();
        let owner = identity("runner");
        let route = route_key(1, 1);
        start_command(&order, &owner);
        if had_task {
            let (_, completion) = tokio::sync::watch::channel(CommandEnd::Finished);
            order.shell_completion(route, 1, completion);
        } else {
            order.shell_ended_without_task(route, 1);
        }
        order.close_route(route).unwrap();
        assert!(matches!(
            admit(
                &order,
                &owner,
                2,
                "read",
                json!({}),
                CallStep::new("msg", 1, vec![0], vec![])
            ),
            Admission::Ready(_)
        ));
    }
}

#[tokio::test(start_paused = true)]
async fn file_readers_do_not_change_the_limit_for_shell_controls_or_writers() {
    let order = StepOrder::default();
    let owner = identity("runner");
    start_command(&order, &owner);
    let followers = [
        "bash",
        "bash_kill",
        "bash_status",
        "bash_watch",
        "bash_write",
        "aft_safety",
    ];
    for (corr, name) in (2..).zip(followers) {
        follower(&order, &owner, corr, name, json!({}));
    }
    let reader = 2 + followers.len() as u64;
    follower(
        &order,
        &owner,
        reader,
        "ast_grep_replace",
        json!({"dryRun":true}),
    );
    advance(Duration::from_millis(1999)).await;
    assert!(poll_ready(&order).is_pending());
    advance(Duration::from_millis(1)).await;
    let released: BTreeSet<_> = (0..followers.len())
        .map(|_| match poll_ready(&order) {
            Poll::Ready(corr) => corr,
            Poll::Pending => panic!("a bounded follower still waits after two seconds"),
        })
        .collect();
    assert_eq!(released, (2..reader).collect());
    assert!(poll_ready(&order).is_pending());
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(reader));
}

#[tokio::test(start_paused = true)]
async fn a_command_handback_releases_the_reader_on_reply_but_not_its_build_job() {
    let order = StepOrder::default();
    let owner = identity("runner");
    start_command(&order, &owner);
    follower(&order, &owner, 2, "read", json!({}));
    follower(&order, &owner, 3, "bash", json!({"runon":"linux"}));

    advance(Duration::from_secs(3)).await;
    assert!(poll_ready(&order).is_pending());
    order.moved_to_background(route_key(1, 1), 1);
    assert!(
        poll_ready(&order).is_pending(),
        "handing off work does not send its reply"
    );
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    assert!(only_wait_log().contains("release=handoff_reply@3000ms"));
    assert!(
        poll_ready(&order).is_pending(),
        "legacy build jobs still wait for the work"
    );
    order.stopped_after_handoff(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(3));
}

#[tokio::test(start_paused = true)]
async fn a_held_reader_sends_periodic_keepalives_until_the_session_stops() {
    let order = StepOrder::default();
    let mut owner = identity("runner");
    Arc::get_mut(&mut owner.0).unwrap().call_keepalive = true;
    start_command(&order, &owner);
    follower(&order, &owner, 2, "read", json!({}));

    let interval = Duration::from_millis(cortexkit_role_tool_provider::KEEPALIVE_INTERVAL_MS);
    let sent = || {
        let mut frames = Vec::new();
        order.send_keepalives(|frame| {
            frames.push(frame);
            true
        });
        frames
    };
    for _ in 0..3 {
        advance(interval).await;
        assert!(poll_ready(&order).is_pending());
        let frames = sent();
        let [ping] = frames.as_slice() else {
            panic!("expected one keepalive, got {frames:?}")
        };
        assert_eq!((ping.header.ty, ping.header.corr), (FrameType::Push, 2));
        assert_eq!(ping.body, cortexkit_role_tool_provider::keepalive_body());
        assert!(sent().is_empty());
    }
    let stopped = order.stop_session(&super::super::stop_session::key_for_route(&owner).unwrap());
    assert_eq!(stopped.len(), 1);
    assert_eq!(stopped[0].frame.frame.header.corr, 2);
    assert!(only_wait_log().contains("release=session_stopped"));
    order.terminal_reply(route_key(1, 1), 1);
    advance(interval).await;
    assert!(poll_ready(&order).is_pending());
    assert!(sent().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_reader_goes_on_before_a_caller_without_keepalives_gives_up() {
    let order = StepOrder::default();
    let mut owner = identity("runner");
    start_command(&order, &owner);
    follower(&order, &owner, 2, "read", json!({}));
    advance(READER_MAX_WAIT - Duration::from_millis(1)).await;
    assert!(poll_ready(&order).is_pending());
    advance(Duration::from_millis(1)).await;
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    assert!(only_wait_log().contains("waited_ms=100000 release=deadline"));

    let order = StepOrder::default();
    Arc::get_mut(&mut owner.0).unwrap().call_keepalive = true;
    start_command(&order, &owner);
    follower(&order, &owner, 2, "read", json!({}));
    advance(READER_MAX_WAIT * 3).await;
    assert!(poll_ready(&order).is_pending());
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn twenty_readers_can_wait_behind_one_command() {
    let order = StepOrder::default();
    let owner = identity("runner");
    start_command(&order, &owner);
    for corr in 2..=21 {
        follower(&order, &owner, corr, "read", json!({}));
    }
    advance(Duration::from_secs(4)).await;
    assert!(poll_ready(&order).is_pending());
    order.terminal_reply(route_key(1, 1), 1);
    let released: BTreeSet<_> = (0..20)
        .map(|_| match poll_ready(&order) {
            Poll::Ready(corr) => corr,
            Poll::Pending => panic!("a released reader is missing"),
        })
        .collect();
    assert_eq!(released, (2..=21).collect());
}

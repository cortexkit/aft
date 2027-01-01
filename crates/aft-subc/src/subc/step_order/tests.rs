use super::*;
use crate::subc::{control_flags, test_support, FrameType, PhaseTrace};
use serde_json::json;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

pub(super) fn identity(session: &str) -> RouteIdentity {
    let (_, root) = test_support::test_root("step-order");
    let mut identity = test_support::route_identity(&root, session);
    Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
    identity
}

pub(super) fn body(name: &str, args: Value, step: &CallStep) -> Value {
    call::step_body(json!({"name": name, "arguments": args}), step).unwrap()
}

pub(super) fn frame(corr: u64, body: Value) -> DecodedFrame {
    frame_on(1, corr, body)
}

pub(super) fn frame_on(channel: u16, corr: u64, body: Value) -> DecodedFrame {
    DecodedFrame {
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            channel,
            1,
            corr,
            serde_json::to_vec(&body).unwrap(),
        )
        .unwrap(),
        phase_trace: PhaseTrace::new(Instant::now().into_std()),
        parsed_body: Default::default(),
        confinement: None,
        launch_restore: None,
        codemode_policies: None,
    }
}

pub(super) fn admit(
    order: &StepOrder,
    owner: &RouteIdentity,
    corr: u64,
    name: &str,
    args: Value,
    step: CallStep,
) -> Admission {
    order.admit(frame(corr, body(name, args, &step)), Some(owner))
}

pub(super) fn poll_ready(order: &StepOrder) -> Poll<u64> {
    pin!(order.next_ready())
        .poll(&mut Context::from_waker(Waker::noop()))
        .map(|decoded| decoded.frame.header.corr)
}

#[test]
fn owner_census_step_order_counts_active_maps_and_custody_payload() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let key = super::super::tool_provider::LedgerEdge::key(&owner, "target");
    let session = SessionKey::of(&owner);
    let step = StepKey(session.clone(), "message".into());
    let ledger = LedgerCall {
        key: key.clone(),
        digest: "digest".into(),
        scope: None,
    };
    let at = |corr| (route_key(1, 1), corr);
    let now = Instant::now();
    let mut r = order.registry.lock().unwrap();
    r.calls.insert(
        at(1),
        Call {
            step: step.clone(),
            index: 0,
            tool: Tool::from_body(&json!({"name": "edit"})),
            writes: true,
            background_shell: false,
            job: false,
            local_task: None,
            shell: None,
            handoff: Handoff::default(),
            gate_checked: true,
            personal_writer: false,
            personal_reader: None,
        },
    );
    r.unrecorded.insert(
        at(2),
        Unrecorded {
            step,
            index: 1,
            touched: now,
            handoff: Handoff::default(),
            tool: Tool::default(),
            writes: false,
        },
    );
    r.waiters.insert(
        at(3),
        Waiter {
            frame: frame(3, json!({"a": 1})),
            earlier: vec![1],
            limits: Limits {
                other: now,
                writers: now,
                reader: None,
            },
            since: now,
            keepalive_at: now,
            job: false,
            reads_only: false,
            owner: owner.clone(),
            ledger: None,
            log: None,
        },
    );
    r.checks.insert(
        at(4),
        KeyCheck {
            frame: frame(4, json!({"b": 2})),
            owner: owner.clone(),
            ledger: ledger.clone(),
            until: now,
            job: false,
            outcome: Arc::default(),
        },
    );
    let charge = WaitCharge {
        session,
        bytes: 42,
        job: false,
    };
    r.replays.push_back(Withdrawal {
        call: ledger,
        request: frame(5, json!({"c": 3})),
        charge: charge.clone(),
    });
    r.withdrawing
        .insert((owner.root.clone(), key), vec![charge]);
    let filled = census::registry_memory(&r);
    assert!(filled.counts["frame_buffer_bytes"] >= 3 * 7);
    let mut log = WaitLog::begin(now, &[0, 1], &[1]).unwrap();
    assert!(log.add_blocker(&[0], 0).is_some());
    log.observe_tools(&r, &r.calls[&at(1)].step, FileAccess::Write);
    r.waiters.get_mut(&at(3)).unwrap().log = Some(log);
    let with_log = census::registry_memory(&r);
    assert!(with_log.estimated_bytes > filled.estimated_bytes);
    assert_eq!(with_log.counts, filled.counts);
    *r = Registry::default();
    let empty = census::registry_memory(&r);
    for field in [
        "calls",
        "unrecorded",
        "waiters",
        "checks",
        "replays",
        "withdrawing",
    ] {
        assert_eq!(filled.counts[field], 1, "{field}");
        assert_eq!(empty.counts[field], 0, "{field}");
    }
    assert_eq!(empty.counts["frame_buffer_bytes"], 0);
    assert!(empty.estimated_bytes < filled.estimated_bytes);
}

#[test]
fn every_catalog_tool_has_a_step_order_classification() {
    for preset in ["head", "worker", "reader"] {
        for model in [None, Some("gpt-5.5"), Some("claude-opus-5-5")] {
            let mut request = json!({"preset":preset,"system_text":{"preset":preset}});
            if let Some(model) = model {
                request["params"] = json!({"model":{"provider":"example","model":model}});
            }
            let catalog = super::super::tool_provider::catalog(request, &[], true).unwrap();
            for entry in catalog["tools"].as_array().unwrap() {
                let name = entry["name"].as_str().unwrap();
                assert!(
                    file_access(name, &Value::Null).is_some(),
                    "classify catalog tool {name}"
                );
            }
        }
    }
    use FileAccess::{Other, Read, Write};
    for (name, args, expected) in [
        ("apply_patch", json!({}), Write),
        ("patch", json!({}), Write),
        ("ast_grep_replace", json!({"dryRun":true}), Read),
        ("ast_replace", json!({"dryRun":false}), Write),
        ("aft_safety", json!({"op":"undo"}), Write),
        ("safety", json!({"op":"restore"}), Write),
        ("safety", json!({"op":"checkpoint"}), Other),
        ("bash_watch", json!({}), Other),
        ("bash", json!({"background":true}), Write),
    ] {
        assert_eq!(file_access(name, &args), Some(expected), "{name} {args}");
    }
}

#[tokio::test(start_paused = true)]
async fn later_read_waits_even_when_it_arrives_first() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            2,
            "read",
            json!({}),
            CallStep::new("msg", 1, vec![0], vec![])
        ),
        Admission::Wait
    ));
    assert!(poll_ready(&order).is_pending());
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "edit",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(poll_ready(&order).is_pending());
    order.finish(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn two_reads_start_together_but_a_writer_waits_for_both() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            2,
            "read",
            json!({}),
            CallStep::new("msg", 1, vec![0], vec![])
        ),
        Admission::Wait
    ));
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "read",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    assert!(matches!(
        admit(
            &order,
            &owner,
            3,
            "edit",
            json!({}),
            CallStep::new("msg", 2, vec![0, 1], vec![])
        ),
        Admission::Wait
    ));
    order.finish(route_key(1, 1), 1);
    assert!(poll_ready(&order).is_pending());
    order.finish(route_key(1, 1), 2);
    assert_eq!(poll_ready(&order), Poll::Ready(3));
}

#[tokio::test(start_paused = true)]
async fn same_step_read_only_waits_for_bash_that_can_write_locally() {
    let owner = identity("runner");
    for (mut args, waits) in [
        (json!({"runon":"linux"}), false),
        (json!({"runon":"linux","return_paths":null}), false),
        (json!({"runon":"linux","return_paths":[]}), false),
        (json!({" runon ":"linux","return_paths":"[ ]"}), false),
        (json!({"runon":"linux","return_paths":["out"]}), true),
        (json!({"runon":"linux"," return_paths ":"[\"out\"]"}), true),
        (json!({"runon":" \t"}), true),
        (json!({"runon":null}), true),
        (json!({}), true),
    ] {
        let order = StepOrder::default();
        args["command"] = json!("echo ready");
        args["background"] = json!(true);
        assert!(matches!(
            admit(
                &order,
                &owner,
                2,
                "read",
                json!({"path":"out"}),
                CallStep::new("msg", 1, vec![0], vec![])
            ),
            Admission::Wait
        ));
        assert!(poll_ready(&order).is_pending());
        assert!(matches!(
            admit(
                &order,
                &owner,
                1,
                "bash",
                args.clone(),
                CallStep::new("msg", 0, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
        let before_start = if waits { Poll::Pending } else { Poll::Ready(2) };
        assert_eq!(poll_ready(&order), before_start, "{args}");
        order.shell_started(route_key(1, 1), 1, true, "bash-1");
        if waits {
            assert_eq!(poll_ready(&order), Poll::Ready(2), "{args}");
        }
    }
}

#[tokio::test(start_paused = true)]
async fn foreground_bash_releases_on_result_and_background_bash_on_start() {
    let order = StepOrder::default();
    let owner = identity("runner");
    for (corr, args) in [
        (1, json!({})),
        (2, json!({})),
        (3, json!({"background":true})),
    ] {
        let earlier = (corr > 1).then(|| (corr - 2) as u32).into_iter().collect();
        let decision = admit(
            &order,
            &owner,
            corr,
            "bash",
            args,
            CallStep::new("msg", corr as u32 - 1, earlier, vec![]),
        );
        assert_eq!(matches!(decision, Admission::Ready(_)), corr == 1);
    }
    assert!(matches!(
        admit(
            &order,
            &owner,
            4,
            "read",
            json!({}),
            CallStep::new("msg", 3, vec![2], vec![])
        ),
        Admission::Wait
    ));
    for corr in [1, 2] {
        order.shell_started(route_key(1, 1), corr, true, "bash-1");
        assert!(poll_ready(&order).is_pending());
        order.finish(route_key(1, 1), corr);
        assert_eq!(poll_ready(&order), Poll::Ready(corr + 1));
    }
    order.shell_started(route_key(1, 1), 3, true, "bash-3");
    assert_eq!(poll_ready(&order), Poll::Ready(4));
}

#[tokio::test(start_paused = true)]
async fn done_skips_even_an_active_writer_and_no_step_bypasses_the_gate() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "edit",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(matches!(
        admit(
            &order,
            &owner,
            2,
            "read",
            json!({}),
            CallStep::new("msg", 2, vec![0, 1], vec![0, 1])
        ),
        Admission::Ready(_)
    ));
    assert!(matches!(
        order.admit(
            frame(3, json!({"name":"read", "arguments":{}})),
            Some(&owner)
        ),
        Admission::Ready(_)
    ));
    assert_eq!(order.registry.lock().unwrap().calls.len(), 2);
}

#[tokio::test(start_paused = true)]
async fn a_read_released_by_a_handoff_still_warns_about_an_overlapping_write() {
    use crate::bash_background::task_identity_scope;
    use crate::context::AppContext;
    use crate::run_tool_call::{run_tool_call, ToolCallContext, ToolCallOutcome};

    fn run(
        owner: &RouteIdentity,
        ctx: &AppContext,
        name: &str,
        args: Value,
        before: impl Fn(),
    ) -> crate::run_tool_call::ToolCallResult {
        let _task_identity = task_identity_scope(Some(owner.task_identity()));
        let call = ToolCallContext {
            project_root: owner.project_root.clone(),
            request_id: format!("test-{name}"),
            session_id: Some(owner.session.clone()),
            standard_edit_grammar: true,
            ..Default::default()
        };
        let format =
            crate::subc_format::FormatContext::from_tool_call(name, &args, &owner.project_root);
        let ToolCallOutcome::Unary(result) = run_tool_call(
            name,
            args,
            &format,
            &call,
            ctx,
            &|req, ctx| {
                before();
                match req.command.as_str() {
                    "batch" => crate::commands::batch::handle_batch(&req, ctx),
                    "read" => crate::commands::read::handle_read(&req, ctx),
                    other => panic!("unexpected dispatch: {other}"),
                }
            },
            None,
            None,
        );
        assert!(result.response.success, "{:?}", result.response);
        result
    }

    let order = StepOrder::default();
    let (dir, root) = test_support::test_root("step-order-timeout");
    let mut owner = test_support::route_identity(&root, "runner");
    Arc::get_mut(&mut owner.0).unwrap().role = RouteRole::ToolProviderV1;
    let path = root.as_path().join("overlap.txt");
    std::fs::write(&path, "old text\n").unwrap();
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config {
            project_root: Some(root.as_path().to_path_buf()),
            file_access: aft_base::config::FileAccessConfig {
                outside_project: aft_base::config::OutsideProject::Refuse,
            },
            storage_dir: Some(dir.path().join("storage")),
            ..Default::default()
        },
    ));
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "edit",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![]),
        ),
        Admission::Ready(_)
    ));
    assert!(matches!(
        admit(
            &order,
            &owner,
            3,
            "read",
            json!({}),
            CallStep::new("msg", 2, vec![0, 1], vec![]),
        ),
        Admission::Wait
    ));

    let (entered_tx, entered_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let edit_owner = owner.clone();
    let edit_ctx = Arc::clone(&ctx);
    let edit = std::thread::spawn(move || {
        run(
            &edit_owner,
            &edit_ctx,
            "edit",
            json!({"path":"overlap.txt", "oldString":"old", "newString":"new"}),
            || {
                entered_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            },
        )
    });
    entered_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    tokio::time::advance(MAX_WAIT - Duration::from_millis(1)).await;
    assert!(poll_ready(&order).is_pending());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert!(
        poll_ready(&order).is_pending(),
        "the missing position does not waive the arrived writer"
    );
    assert!(order.handoff(route_key(1, 1), 1));
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(3));
    let result = run(&owner, &ctx, "read", json!({"path":"overlap.txt"}), || {});
    resume_tx.send(()).unwrap();
    edit.join().unwrap();
    assert!(result
        .text
        .contains("Another call was still changing this file while it was read."));
    assert_eq!(result.response.data["concurrent_change"], true);
}

#[tokio::test(start_paused = true)]
async fn different_sessions_and_messages_are_independent() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let other = identity("other-runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "edit",
            json!({}),
            CallStep::new("first", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(matches!(
        admit(
            &order,
            &owner,
            2,
            "read",
            json!({}),
            CallStep::new("second", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(matches!(
        admit(
            &order,
            &other,
            3,
            "read",
            json!({}),
            CallStep::new("first", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(matches!(
        admit(
            &order,
            &owner,
            4,
            "read",
            json!({}),
            CallStep::new("second", 1, vec![0], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(matches!(
        admit(
            &order,
            &other,
            5,
            "read",
            json!({}),
            CallStep::new("first", 1, vec![0], vec![])
        ),
        Admission::Ready(_)
    ));
    assert_eq!(order.registry.lock().unwrap().steps.len(), 3);
}

#[tokio::test(start_paused = true)]
async fn a_follower_reuses_a_recent_finished_index_then_it_expires() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "edit",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    order.finish(route_key(1, 1), 1);
    assert!(order.registry.lock().unwrap().steps.is_empty());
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
    order.finish(route_key(1, 1), 2);
    tokio::time::advance(RECENT_IDLE).await;
    assert!(poll_ready(&order).is_pending());
    assert!(order.registry.lock().unwrap().recent.is_empty());
    assert!(matches!(
        admit(
            &order,
            &owner,
            3,
            "read",
            json!({}),
            CallStep::new("msg", 2, vec![0], vec![])
        ),
        Admission::Wait
    ));
}

#[tokio::test(start_paused = true)]
async fn raw_harness_binds_do_not_share_step_positions() {
    let order = StepOrder::default();
    let owner = |harness: &str| {
        let mut owner = identity("runner");
        Arc::get_mut(&mut owner.0).unwrap().harness = harness.into();
        owner
    };
    let left = owner("opencode2");
    let right = owner("claude-code");
    assert_eq!(left.task_identity(), right.task_identity());
    for (corr, owner, name) in [(1, &left, "edit"), (2, &right, "read")] {
        assert!(matches!(
            admit(
                &order,
                owner,
                corr,
                name,
                json!({}),
                CallStep::new("msg", 0, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
    }
    assert!(
        matches!(
            admit(
                &order,
                &right,
                3,
                "read",
                json!({}),
                CallStep::new("msg", 1, vec![0], vec![])
            ),
            Admission::Ready(_)
        ),
        "a writer on another raw bind cannot block this read"
    );
}

#[tokio::test(start_paused = true)]
async fn pty_releases_followers_at_shell_start() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "bash",
            json!({"pty":true}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(matches!(
        admit(
            &order,
            &owner,
            2,
            "read",
            json!({}),
            CallStep::new("msg", 1, vec![0], vec![])
        ),
        Admission::Wait
    ));
    assert!(poll_ready(&order).is_pending());
    order.shell_started(route_key(1, 1), 1, true, "bash-1");
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn step_order_overflow_runs_without_tracking_at_session_and_global_caps() {
    let owner = identity("busy");
    let order = StepOrder::default();
    for corr in 0..=32 {
        let outcome = admit(
            &order,
            &owner,
            corr,
            "read",
            json!({}),
            CallStep::new(format!("msg:{corr}"), 1, vec![0], vec![]),
        );
        assert_eq!(
            matches!(outcome, Admission::Wait),
            corr < 32,
            "waiter {corr}"
        );
    }
    let order = StepOrder::default();
    for corr in 0..=64 {
        assert!(matches!(
            admit(
                &order,
                &owner,
                corr,
                "edit",
                json!({}),
                CallStep::new(format!("msg:{corr}"), 0, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
    }
    assert_eq!(order.registry.lock().unwrap().steps.len(), 64);
    let order = StepOrder::default();
    for corr in 0..=512 {
        let owner = identity(&format!("session:{}", corr / 64));
        assert!(matches!(
            admit(
                &order,
                &owner,
                corr,
                "edit",
                json!({}),
                CallStep::new(format!("msg:{corr}"), 0, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
    }
    assert_eq!(order.registry.lock().unwrap().steps.len(), 512);
}

#[tokio::test(start_paused = true)]
async fn step_order_bounds_waiter_body_bytes() {
    let order = StepOrder::default();
    let owner = identity("busy");
    let args = json!({"content":"x".repeat(1 << 20)});
    for corr in 0..=7 {
        let outcome = admit(
            &order,
            &owner,
            corr,
            "write",
            args.clone(),
            CallStep::new(format!("msg:{corr}"), 1, vec![0], vec![]),
        );
        assert_eq!(
            matches!(outcome, Admission::Wait),
            corr < 7,
            "one MiB plus envelope per waiter"
        );
    }
}

#[tokio::test(start_paused = true)]
async fn busy_session_cannot_evict_another_sessions_tombstone() {
    let order = StepOrder::default();
    let quiet = identity("quiet");
    let busy = identity("busy");
    assert!(matches!(
        admit(
            &order,
            &quiet,
            0,
            "read",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    order.finish(route_key(1, 1), 0);
    for corr in 1..=513 {
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(
            admit(
                &order,
                &busy,
                corr,
                "read",
                json!({}),
                CallStep::new(format!("msg:{corr}"), 0, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
        order.finish(route_key(1, 1), corr);
    }
    assert!(
        matches!(
            admit(
                &order,
                &quiet,
                514,
                "read",
                json!({}),
                CallStep::new("msg", 1, vec![0], vec![])
            ),
            Admission::Ready(_)
        ),
        "the quiet session still knows its earlier call finished"
    );
}

#[tokio::test(start_paused = true)]
async fn recent_steps_evict_oldest_entries_even_in_one_busy_session() {
    let order = StepOrder::default();
    let owner = identity("runner");
    for corr in 0..=RECENT_STEPS_PER_SESSION as u64 {
        assert!(matches!(
            admit(
                &order,
                &owner,
                corr,
                "read",
                json!({}),
                CallStep::new(format!("msg:{corr}"), 0, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
        order.finish(route_key(1, 1), corr);
        tokio::time::advance(Duration::from_millis(1)).await;
    }
    let registry = order.registry.lock().unwrap();
    assert_eq!(registry.recent.len(), RECENT_STEPS_PER_SESSION);
    assert!(!registry
        .recent
        .contains_key(&StepKey(SessionKey::of(&owner), "msg:0".into())));
    assert!(registry.recent.contains_key(&StepKey(
        SessionKey::of(&owner),
        format!("msg:{RECENT_STEPS_PER_SESSION}")
    )));
}

#[tokio::test(start_paused = true)]
async fn cancellation_removes_the_waiter_before_its_deadline() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "edit",
            json!({}),
            CallStep::new("msg", 1, vec![0], vec![])
        ),
        Admission::Wait
    ));
    assert!(poll_ready(&order).is_pending());
    assert!(order.cancel(route_key(1, 1), 1).is_some());
    assert!(order.registry.lock().unwrap().steps.is_empty());
    tokio::time::advance(MAX_WAIT).await;
    assert!(poll_ready(&order).is_pending());
}

#[tokio::test(start_paused = true)]
async fn withdraw_claims_only_waiters_not_released_by_the_gate() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let keyed_frame = |corr| {
        let mut call = body("edit", json!({}), &CallStep::new("msg", 1, vec![0], vec![]));
        call["call_key"] = json!("target");
        frame(corr, call)
    };
    let key = super::super::tool_provider::LedgerEdge::key(&owner, "target");
    let ledger = LedgerCall {
        key: key.clone(),
        digest: "digest".into(),
        scope: None,
    };
    let checking = order
        .begin_key_check(keyed_frame(2), &owner, ledger.clone())
        .ok()
        .unwrap();
    let fresh = order
        .begin_key_check(keyed_frame(5), &owner, ledger.clone())
        .ok()
        .unwrap();
    order.key_checked(&fresh, Ok(None));
    assert!(poll_ready(&order).is_pending());
    let mut withdrawn = order.withdraw(&key, &owner.root, None);
    order.key_checked(&checking, Ok(None));
    withdrawn.sort_by_key(|claim| claim.request.frame.header.corr);
    assert_eq!(
        withdrawn
            .iter()
            .map(|claim| claim.request.frame.header.corr)
            .collect::<Vec<_>>(),
        [2, 5]
    );
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "read",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    order.finish(route_key(1, 1), 1);
    assert!(poll_ready(&order).is_pending());

    let mut call = body(
        "edit",
        json!({}),
        &CallStep::new("next", 1, vec![0], vec![]),
    );
    call["call_key"] = json!("target");
    let checked = order
        .begin_key_check(frame(4, call), &owner, ledger)
        .ok()
        .unwrap();
    order.key_checked(&checked, Ok(None));
    assert!(poll_ready(&order).is_pending());
    assert!(matches!(
        admit(
            &order,
            &owner,
            3,
            "read",
            json!({}),
            CallStep::new("next", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    order.finish(route_key(1, 1), 3);
    assert_eq!(poll_ready(&order), Poll::Ready(4));
    assert!(
        order.withdraw(&key, &owner.root, None).is_empty(),
        "released call belongs to the ledger path"
    );
}

#[tokio::test(start_paused = true)]
async fn withdraw_claims_a_call_under_its_own_epoch_or_an_older_one_than_the_route() {
    let owner = identity("runner");
    let key = super::super::tool_provider::LedgerEdge::key(&owner, "target");
    let scope = |scope_ref: &str, scope_epoch| {
        Some(ScopeIdentity {
            owner: "reserved:owner".into(),
            scope_ref: scope_ref.into(),
            scope_epoch,
        })
    };
    for (made_under, route, permitted) in [
        (scope("ref", 7), scope("ref", 7), true),
        (scope("ref", 7), scope("ref", 9), true),
        (scope("ref", 7), scope("ref", 6), false),
        (scope("ref", 7), scope("other", 9), false),
        (scope("ref", 7), None, false),
        (None, scope("ref", 7), false),
        (None, None, true),
    ] {
        // One call waits for its step, the other for the lookup of its key.
        for checked in [true, false] {
            let case = format!("{made_under:?} on {route:?}, checked={checked}");
            let order = StepOrder::default();
            let mut call = body("edit", json!({}), &CallStep::new("msg", 1, vec![0], vec![]));
            call["call_key"] = json!("target");
            let ledger = LedgerCall {
                key: key.clone(),
                digest: "digest".into(),
                scope: made_under.clone(),
            };
            let check = order
                .begin_key_check(frame(2, call), &owner, ledger)
                .ok()
                .unwrap();
            if checked {
                order.key_checked(&check, Ok(None));
            }
            assert!(poll_ready(&order).is_pending());
            assert_eq!(order.is_waiting(route_key(1, 1), 2), checked);

            let claims = order.withdraw(&key, &owner.root, route.as_ref());
            assert_eq!(claims.len(), usize::from(permitted), "{case}");
            let left = order.waiting_call(&key, &owner.root);
            assert_eq!(left.is_none(), permitted, "{case}");
            let call = left.unwrap_or_else(|| claims[0].call.clone());
            assert_eq!(call.scope, made_under, "{case}");

            tokio::time::advance(MAX_WAIT).await;
            order.key_checked(&check, Ok(None));
            assert_eq!(poll_ready(&order).is_ready(), !permitted, "{case}");
        }
    }
}

#[test]
fn malformed_step_uses_wire_contract_error() {
    let owner = identity("runner");
    for step in [
        Value::Null,
        json!({"message_id":"msg", "index":0, "earlier":[]}),
    ] {
        let incoming = frame(1, json!({"name":"read", "arguments":{}, "step":step}));
        let Admission::Invalid(_, error) = StepOrder::default().admit(incoming, Some(&owner))
        else {
            panic!("malformed step must be rejected")
        };
        assert_eq!(error.code, "invalid_request");
        assert_eq!(
            serde_json::to_value(error).unwrap()["detail"]["field"],
            "step"
        );
    }
}

fn checked_edit(order: &StepOrder, owner: &RouteIdentity, corr: u64) -> Arc<KeyCheckResult> {
    let request = frame(
        corr,
        body("edit", json!({}), &CallStep::new("msg", 0, vec![], vec![])),
    );
    order
        .begin_key_check(
            request,
            owner,
            LedgerCall {
                key: super::super::tool_provider::LedgerEdge::key(owner, &format!("key-{corr}")),
                digest: "digest".into(),
                scope: None,
            },
        )
        .ok()
        .expect("check has capacity")
}

fn queued_follower(order: &StepOrder, owner: &RouteIdentity) {
    queue_follower(order, owner, "read");
}

fn queue_follower(order: &StepOrder, owner: &RouteIdentity, tool: &str) {
    assert!(matches!(
        admit(
            order,
            owner,
            2,
            tool,
            json!({}),
            CallStep::new("msg", 1, vec![0], vec![])
        ),
        Admission::Wait
    ));
}

#[tokio::test(start_paused = true)]
async fn step_order_withdrawn_preflight_releases_its_follower() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let check = checked_edit(&order, &owner, 1);
    queued_follower(&order, &owner);
    let key = super::super::tool_provider::LedgerEdge::key(&owner, "key-1");
    assert_eq!(order.withdraw(&key, &owner.root, None).len(), 1);
    order.key_checked(&check, Ok(None)); // A withdrawn lookup must not re-enroll the call.
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn step_order_settled_replay_releases_its_follower() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let check = checked_edit(&order, &owner, 1);
    queued_follower(&order, &owner);
    order.key_checked(&check, Ok(Some(LedgerAdmission::Conflict)));
    assert_eq!(poll_ready(&order), Poll::Ready(1));
    assert!(poll_ready(&order).is_pending());
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

// A probe that finishes after this point is logged by its submitter, because
// nothing reads its result or timings any more.
#[tokio::test(start_paused = true)]
async fn key_check_is_abandoned_once_the_gate_admits_the_call_at_its_deadline() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let check = checked_edit(&order, &owner, 1);
    assert!(poll_ready(&order).is_pending());
    assert!(
        !KeyCheckResult::abandoned(&check),
        "the gate still waits for the probe"
    );
    tokio::time::advance(MAX_WAIT + Duration::from_millis(10)).await;
    assert_eq!(poll_ready(&order), Poll::Ready(1));
    assert!(
        KeyCheckResult::abandoned(&check),
        "past its deadline the gate admits the call without the probe"
    );
}

#[tokio::test(start_paused = true)]
async fn step_order_custody_claim_retains_its_waiter_budget() {
    let order = StepOrder::default();
    let owner = identity("busy");
    for corr in 1..=16 {
        checked_edit(&order, &owner, corr);
    }
    let key = super::super::tool_provider::LedgerEdge::key(&owner, "key-1");
    let claims = order.withdraw(&key, &owner.root, None);
    assert_eq!(claims.len(), 1);
    let next = |corr| {
        admit(
            &order,
            &owner,
            corr,
            "bash_status",
            json!({}),
            CallStep::new("overflow", 1, vec![0], vec![]),
        )
    };
    assert!(
        matches!(next(17), Admission::Ready(_)),
        "the in-custody frame still occupies a waiter slot"
    );
    order.finish_withdrawal(&owner.root, &key);
    drop(claims);
    assert!(matches!(next(18), Admission::Wait));
}

#[tokio::test(start_paused = true)]
async fn step_order_custody_replay_retains_bytes_until_dequeued() {
    let order = Arc::new(StepOrder::default());
    let owner = identity("runner");
    let payload = json!({"content":"x".repeat(1 << 20)});
    let key = |corr| super::super::tool_provider::LedgerEdge::key(&owner, &format!("key-{corr}"));
    let check = |corr| {
        order.begin_key_check(
            frame(
                corr,
                body(
                    "write",
                    payload.clone(),
                    &CallStep::new("msg", 0, vec![], vec![]),
                ),
            ),
            &owner,
            LedgerCall {
                key: key(corr),
                digest: "digest".into(),
                scope: None,
            },
        )
    };
    for corr in 1..=7 {
        assert!(check(corr).is_ok());
    }
    let claim = order.withdraw(&key(1), &owner.root, None).pop().unwrap();
    assert!(check(8).is_err(), "custody still holds the body");
    let mut completion = order.custody_completion(&owner.root, &key(1));
    completion.replay(claim);
    drop(completion);
    assert!(check(8).is_err(), "the ready replay still holds the body");
    assert_eq!(poll_ready(&order), Poll::Ready(1));
    assert!(check(8).is_ok());
}

#[tokio::test(start_paused = true)]
async fn step_order_retains_a_stop_seen_before_cancel_handoff() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "edit",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    queued_follower(&order, &owner);
    order.stopped_after_handoff(route_key(1, 1), 1);
    order.handoff(route_key(1, 1), 1);
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(
        poll_ready(&order),
        Poll::Ready(2),
        "the completion task observed the stop before the frame loop marked handoff"
    );
}

#[tokio::test(start_paused = true)]
async fn a_keyed_call_refused_before_its_key_check_settles_its_position() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let mut keyed = body("edit", json!({}), &CallStep::new("msg", 0, vec![], vec![]));
    keyed["call_key"] = json!("refused-before-check");
    assert!(matches!(
        order.admit(frame(1, keyed), Some(&owner)),
        Admission::Ready(_)
    ));
    queued_follower(&order, &owner);
    assert!(poll_ready(&order).is_pending());
    // The refusal replies without the call ever taking a position.
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    order.terminal_reply(route_key(1, 1), 2);
    assert!(matches!(
        admit(
            &order,
            &owner,
            3,
            "read",
            json!({}),
            CallStep::new("msg", 2, vec![0, 1], vec![])
        ),
        Admission::Ready(_)
    ));
}

#[tokio::test(start_paused = true)]
async fn a_malformed_step_refusal_settles_the_position_it_names() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let malformed = json!({"message_id":"msg", "index":0, "earlier":[], "done":[3]});
    let incoming = frame(1, json!({"name":"edit", "arguments":{}, "step":malformed}));
    assert!(matches!(
        order.admit(incoming, Some(&owner)),
        Admission::Invalid(_, _)
    ));
    order.terminal_reply(route_key(1, 1), 1);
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

#[tokio::test(start_paused = true)]
async fn a_timed_out_wait_reports_missing_positions_and_running_writers() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "bash",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    order.shell_started(route_key(1, 1), 1, false, "bash-1");
    // Position 1 never reaches this provider.
    assert!(matches!(
        admit(
            &order,
            &owner,
            3,
            "grep",
            json!({}),
            CallStep::new("msg", 2, vec![0, 1], vec![])
        ),
        Admission::Wait
    ));
    tokio::time::advance(MAX_WAIT).await;
    assert!(poll_ready(&order).is_pending());
    tokio::time::advance(MAX_WAIT).await;
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(3));
    let report = only_wait_log();
    assert!(
        report.contains("tool=grep channel=1 epoch=1 corr=3 "),
        "{report}"
    );
    assert!(
        report.contains("waited_ms=4000 release=missing_earlier "),
        "{report}"
    );
    assert!(
        report
            .contains("0:bash:writes:foreground:local:return_paths=false:phase=running->running:"),
        "{report}"
    );
    assert!(
        report.contains("1:missing:unknown:tools_cut=0:release=missing_earlier@4000ms"),
        "{report}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_timed_out_wait_reports_queued_calls_apart_from_running_ones() {
    let order = StepOrder::default();
    let owner = identity("runner");
    // Position 0 never reaches this provider, so the edit at position 1
    // queues behind it and never starts.
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "edit",
            json!({}),
            CallStep::new("msg", 1, vec![0], vec![])
        ),
        Admission::Wait
    ));
    assert!(matches!(
        admit(
            &order,
            &owner,
            2,
            "bash_status",
            json!({}),
            CallStep::new("msg", 2, vec![0, 1], vec![])
        ),
        Admission::Wait
    ));
    tokio::time::advance(MAX_WAIT).await;
    // Both releases can hit the deadline; the read records the positions as
    // they were at its entry, regardless of which waiter resumes first.
    assert!(poll_ready(&order).is_ready());
    assert!(poll_ready(&order).is_ready());
    let lines = wait_log::take_logs();
    let report = lines
        .iter()
        .find(|line| line.contains("tool=bash_status "))
        .unwrap();
    assert!(report.contains("0:missing:unknown:"), "{report}");
    assert!(report.contains("1:edit:writes:gate=queued:"), "{report}");
}

#[tokio::test(start_paused = true)]
async fn a_timed_out_wait_reports_a_running_untracked_writer_as_running_not_missing() {
    let order = StepOrder::default();
    let owner = identity("runner");
    // The writer at position 0 goes on untracked and outlasts the wait.
    untracked_writer(&order, &owner, 100);
    queue_follower(&order, &owner, "bash_status");
    tokio::time::advance(MAX_WAIT).await;
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    let report = only_wait_log();
    assert!(
        report.contains("0:edit:unknown:tools_cut=0:release=deadline@2000ms"),
        "{report}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_timed_out_wait_reports_an_unchecked_keyed_call_as_queued_not_missing() {
    let order = StepOrder::default();
    let owner = identity("runner");
    // A keyed call at position 0 is held untracked while its ledger check
    // runs, as admission records it, and has not started yet.
    order.registry.lock().unwrap().note_unrecorded(
        (route_key(1, 1), 1),
        StepKey(SessionKey::of(&owner), "msg".into()),
        0,
        Instant::now(),
        Tool::from_body(&json!({"name":"edit"})),
        true,
    );
    let _check = checked_edit(&order, &owner, 1);
    queue_follower(&order, &owner, "bash_status");
    tokio::time::advance(MAX_WAIT).await;
    assert!(poll_ready(&order).is_ready());
    assert!(poll_ready(&order).is_ready());
    let report = only_wait_log();
    assert!(
        report.contains("0:edit:unknown:gate=key_check:tools_cut=0:release=deadline@2000ms"),
        "{report}"
    );
}

pub(super) fn only_wait_log() -> String {
    let lines = wait_log::take_logs();
    let [line] = lines.as_slice() else {
        panic!("expected one wait log, got {lines:?}")
    };
    line.clone()
}

fn wait_behind_bash(order: &StepOrder, args: Value, start: bool) {
    let owner = identity("runner");
    assert!(matches!(
        admit(
            order,
            &owner,
            1,
            "bash",
            args,
            CallStep::new("private-message-id", 1, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    if start {
        order.shell_started(route_key(1, 1), 1, false, "bash-1");
    }
    assert!(matches!(
        admit(
            order,
            &owner,
            2,
            "read",
            json!({}),
            CallStep::new("private-message-id", 2, vec![0, 1], vec![0])
        ),
        Admission::Wait
    ));
}

#[tokio::test(start_paused = true)]
async fn long_wait_logs_one_running_foreground_bash_and_the_slow_call_id() {
    let order = StepOrder::default();
    wait_behind_bash(&order, json!({"command":"private-command"}), true);
    tokio::time::advance(Duration::from_millis(650)).await;
    order.terminal_reply(route_key(1, 1), 1);
    tokio::time::advance(Duration::from_millis(25)).await;
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    let report = only_wait_log();
    for field in [
        "channel=1 epoch=1 corr=2 ",
        "earlier=[0, 1] earlier_cut=0 done=[0] done_cut=0 ",
        "waited_ms=675 release=ready ",
        "1:bash:writes:foreground:local:return_paths=false:phase=running->running:task=bash-1:tools_cut=0:release=terminal@650ms",
    ] {
        assert!(report.contains(field), "missing {field}: {report}");
    }
    assert!(!report.contains("private-"), "{report}");
    assert!(poll_ready(&order).is_pending());
    assert!(wait_log::take_logs().is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_short_step_wait_emits_no_record() {
    let order = StepOrder::default();
    wait_behind_bash(&order, json!({}), true);
    tokio::time::advance(Duration::from_millis(499)).await;
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    assert!(wait_log::take_logs().is_empty());
}

#[tokio::test(start_paused = true)]
async fn step_wait_log_records_a_shell_that_arrives_after_its_follower() {
    let order = StepOrder::default();
    let owner = identity("runner");
    queued_follower(&order, &owner);
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "bash",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    order.shell_started(route_key(1, 1), 1, false, "bash-1");
    assert!(poll_ready(&order).is_pending());
    tokio::time::advance(Duration::from_millis(550)).await;
    order.terminal_reply(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    let report = only_wait_log();
    assert!(
        report.contains(
            "0:bash:writes:foreground:local:return_paths=false:phase=starting->running:task=bash-1"
        ),
        "{report}"
    );
    assert!(report.contains("release=terminal@650ms"), "{report}");
    assert!(report.contains("arrived_at=100ms"), "{report}");
}

#[tokio::test(start_paused = true)]
async fn step_wait_log_records_a_position_reopened_during_the_wait() {
    let order = StepOrder::default();
    let owner = identity("runner");
    for (corr, index) in [(1, 0), (2, 1)] {
        assert!(matches!(
            admit(
                &order,
                &owner,
                corr,
                "edit",
                json!({}),
                CallStep::new("msg", index, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
    }
    order.terminal_reply(route_key(1, 1), 1);
    assert!(matches!(
        admit(
            &order,
            &owner,
            3,
            "read",
            json!({}),
            CallStep::new("msg", 2, vec![0, 1], vec![])
        ),
        Admission::Wait
    ));
    tokio::time::advance(Duration::from_millis(100)).await;
    assert!(matches!(
        admit(
            &order,
            &owner,
            4,
            "bash",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    order.shell_started(route_key(1, 1), 4, false, "bash-4");
    tokio::time::advance(Duration::from_millis(200)).await;
    order.terminal_reply(route_key(1, 1), 2);
    assert!(poll_ready(&order).is_pending());
    tokio::time::advance(MAX_WAIT - Duration::from_millis(300)).await;
    assert!(poll_ready(&order).is_pending());
    order.terminal_reply(route_key(1, 1), 4);
    assert_eq!(poll_ready(&order), Poll::Ready(3));
    let report = only_wait_log();
    assert!(
        report.contains("1:edit:writes:tools_cut=0:release=terminal@300ms"),
        "{report}"
    );
    assert!(report.contains("0:bash:writes:foreground:local:return_paths=false:phase=starting->running:task=bash-4:arrived_at=100ms:tools_cut=0:release=terminal@2000ms"), "{report}");
}

#[tokio::test(start_paused = true)]
async fn step_wait_log_counts_an_omitted_reopened_position_only_once() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let admit_edit = |corr, index| {
        assert!(matches!(
            admit(
                &order,
                &owner,
                corr,
                "edit",
                json!({}),
                CallStep::new("msg", index, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
    };
    admit_edit(1, 12);
    order.terminal_reply(route_key(1, 1), 1);
    assert!(matches!(
        admit(
            &order,
            &owner,
            2,
            "read",
            json!({}),
            CallStep::new("msg", 15, (0..15).collect(), vec![14])
        ),
        Admission::Wait
    ));
    // Positions 0–11 fill the detailed slots; 13 is omitted at entry.
    // Retrying 12 twice adds one omission, while 14 was submitted as done.
    for (corr, index) in [(3, 12), (4, 12), (5, 14)] {
        admit_edit(corr, index);
        order.terminal_reply(route_key(1, 1), corr);
    }
    tokio::time::advance(MAX_WAIT).await;
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    let report = only_wait_log();
    assert_eq!(report.matches(":missing:unknown:").count(), 12, "{report}");
    assert!(report.ends_with(" blockers_cut=2"), "{report}");
}

#[tokio::test(start_paused = true)]
async fn step_wait_log_records_powershell_mode_and_phase() {
    let order = StepOrder::default();
    let owner = identity("runner");
    assert!(matches!(
        admit(
            &order,
            &owner,
            1,
            "powershell",
            json!({"pty": true}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    queued_follower(&order, &owner);
    tokio::time::advance(Duration::from_millis(600)).await;
    order.shell_started(route_key(1, 1), 1, true, "bash-1");
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    let report = only_wait_log();
    assert!(report.contains("0:powershell:writes:pty:local:return_paths=false:phase=starting->running:task=bash-1:tools_cut=0:release=shell_start@600ms"), "{report}");
}

#[tokio::test(start_paused = true)]
async fn step_wait_log_caps_late_tools_without_counting_a_key_check_twice() {
    let order = StepOrder::default();
    let owner = identity("runner");
    queued_follower(&order, &owner);
    for corr in [1, 3, 4] {
        let mut keyed = body("edit", json!({}), &CallStep::new("msg", 0, vec![], vec![]));
        keyed["call_key"] = json!(format!("key-{corr}"));
        assert!(matches!(
            order.admit(frame(corr, keyed), Some(&owner)),
            Admission::Ready(_)
        ));
        let check = checked_edit(&order, &owner, corr);
        order.key_checked(&check, Ok(None));
        assert_eq!(poll_ready(&order), Poll::Ready(corr));
    }
    tokio::time::advance(Duration::from_millis(600)).await;
    for corr in [1, 3, 4] {
        order.terminal_reply(route_key(1, 1), corr);
    }
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    let report = only_wait_log();
    assert_eq!(report.matches("edit:writes").count(), 2, "{report}");
    assert!(
        report.contains("tools_cut=1:release=terminal@600ms"),
        "{report}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_long_wait_logs_remote_shape_and_phase_without_arguments() {
    let order = StepOrder::default();
    wait_behind_bash(
        &order,
        json!({"runon":"private-runner","return_paths":["private-path"]}),
        false,
    );
    order.shell_started(route_key(1, 1), 1, false, "bash-1");
    tokio::time::advance(Duration::from_millis(600)).await;
    assert!(order.cancel(route_key(1, 1), 2).is_some());
    let report = only_wait_log();
    assert!(report.contains("release=cancelled blockers=[1:bash:writes:foreground:remote:return_paths=true:phase=starting->remote_registered"), "{report}");
    assert!(!report.contains("private-"), "{report}");
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_writer_past_the_tracking_limit_settles_only_when_it_stops() {
    let order = StepOrder::default();
    let owner = identity("runner");
    // Fill the session's step limit so the writer below goes on untracked.
    for corr in 10..10 + ACTIVE_STEPS_PER_SESSION as u64 {
        assert!(matches!(
            admit(
                &order,
                &owner,
                corr,
                "edit",
                json!({}),
                CallStep::new(format!("fill:{corr}"), 0, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
    }
    let writer = 100;
    assert!(matches!(
        admit(
            &order,
            &owner,
            writer,
            "edit",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(order
        .registry
        .lock()
        .unwrap()
        .unrecorded
        .contains_key(&(route_key(1, 1), writer)));
    // One filler ends, which leaves room to track the writer's follower.
    order.terminal_reply(route_key(1, 1), 10);
    queued_follower(&order, &owner);
    // The client cancels the writer: the frame loop hands its reply off and
    // answers the cancellation while the worker is still stopping.
    let handed_off = order.handoff(route_key(1, 1), writer);
    assert!(handed_off);
    assert!(
        poll_ready(&order).is_pending(),
        "the reply has not been sent"
    );
    order.terminal_reply(route_key(1, 1), writer);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
    let key = StepKey(SessionKey::of(&owner), "msg".into());
    assert!(!order.registry.lock().unwrap().position_finished(&key, 0));
    order.stopped_after_handoff(route_key(1, 1), writer);
    assert!(order.registry.lock().unwrap().position_finished(&key, 0));
}

/// Admit an edit at position 0 of step `msg` after filling the session's step
/// limit, so the edit goes on without taking a position. One filler then ends,
/// which leaves room to track the calls that follow.
fn untracked_writer(order: &StepOrder, owner: &RouteIdentity, writer: u64) {
    for corr in 10..10 + ACTIVE_STEPS_PER_SESSION as u64 {
        assert!(matches!(
            admit(
                order,
                owner,
                corr,
                "edit",
                json!({}),
                CallStep::new(format!("fill:{corr}"), 0, vec![], vec![])
            ),
            Admission::Ready(_)
        ));
    }
    assert!(matches!(
        admit(
            order,
            owner,
            writer,
            "edit",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    assert!(order
        .registry
        .lock()
        .unwrap()
        .unrecorded
        .contains_key(&(route_key(1, 1), writer)));
    order.terminal_reply(route_key(1, 1), 10);
}

#[tokio::test(start_paused = true)]
async fn a_refused_retry_does_not_settle_a_position_whose_untracked_writer_still_runs() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let writer = 100;
    untracked_writer(&order, &owner, writer);
    queued_follower(&order, &owner);
    // A retry at the writer's position is refused for its malformed step.
    let malformed = json!({"message_id":"msg", "index":0, "earlier":[], "done":[3]});
    let retry = frame(3, json!({"name":"edit", "arguments":{}, "step":malformed}));
    assert!(matches!(
        order.admit(retry, Some(&owner)),
        Admission::Invalid(_, _)
    ));
    order.terminal_reply(route_key(1, 1), 3);
    assert!(
        poll_ready(&order).is_pending(),
        "the retry's refusal must not settle the position while the writer runs"
    );
    order.terminal_reply(route_key(1, 1), writer);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn a_tracked_call_does_not_settle_a_position_whose_untracked_writer_still_runs() {
    let order = StepOrder::default();
    let owner = identity("runner");
    let writer = 100;
    untracked_writer(&order, &owner, writer);
    // The client cancels the writer: its reply is handed off while the worker
    // is still stopping.
    assert!(order.handoff(route_key(1, 1), writer));
    order.terminal_reply(route_key(1, 1), writer);
    // A retry at the same position now fits under the limit and is tracked.
    assert!(matches!(
        admit(
            &order,
            &owner,
            3,
            "edit",
            json!({}),
            CallStep::new("msg", 0, vec![], vec![])
        ),
        Admission::Ready(_)
    ));
    queue_follower(&order, &owner, "bash_status");
    order.terminal_reply(route_key(1, 1), 3);
    assert!(
        poll_ready(&order).is_pending(),
        "the tracked retry must not settle the position while the writer may still change files"
    );
    order.stopped_after_handoff(route_key(1, 1), writer);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn a_writer_retried_past_the_tracking_limit_reopens_a_refused_position() {
    let order = StepOrder::default();
    let owner = identity("runner");
    // A malformed call at position 0 is refused, and its reply comes first.
    let malformed = json!({"message_id":"msg", "index":0, "earlier":[], "done":[3]});
    let refused = frame(3, json!({"name":"edit", "arguments":{}, "step":malformed}));
    assert!(matches!(
        order.admit(refused, Some(&owner)),
        Admission::Invalid(_, _)
    ));
    order.terminal_reply(route_key(1, 1), 3);
    // A valid writer retries position 0 while the tracking limit is full.
    let writer = 100;
    untracked_writer(&order, &owner, writer);
    // A filler has ended, so the follower is tracked, and it must still wait
    // for the writer rather than start on the refusal's older reply.
    queued_follower(&order, &owner);
    assert!(poll_ready(&order).is_pending());
    order.terminal_reply(route_key(1, 1), writer);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

/// One step of a sequence that exercises position 0 of step `msg`. Requests
/// are named by route channel and correlation id.
#[derive(Clone, Copy, Debug)]
enum Op {
    /// A call at the position is refused for its malformed step.
    Refuse(u16, u64),
    /// A tracked edit at the position.
    Writer(u16, u64),
    /// An edit at the position while the session's call limit is full.
    PastLimit(u16, u64),
    /// An edit at the position while every limit is full, so nothing holds it.
    PastEveryLimit(u16, u64),
    Reply(u16, u64),
    Handoff(u16, u64),
    Stop(u16, u64),
    /// A read at another position of the step starts and ends, which keeps
    /// the step's entry fresh.
    Touch,
    /// This many seconds pass and stale entries expire.
    Advance(u64),
    CloseRoute(u16),
}

/// The rule on `Registry`, kept independently of it: the position is finished
/// exactly when a request at it settled since the last request at it arrived
/// and no request the registry holds there is unfinished.
#[derive(Default)]
struct PositionModel {
    now: u64,
    touched: u64,
    settled: bool,
    held: HashMap<(u16, u64), Held>,
}

struct Held {
    tracked: bool,
    noted: u64,
    handed_off: bool,
    stopped: bool,
}

impl PositionModel {
    fn finished(&self) -> bool {
        self.settled && self.held.is_empty()
    }

    /// `held` is `None` for a request the registry cannot hold.
    fn arrive(&mut self, request: (u16, u64), held: Option<bool>) {
        self.settled = false;
        if let Some(tracked) = held {
            if tracked {
                self.touched = self.now;
            }
            self.held.insert(
                request,
                Held {
                    tracked,
                    noted: self.now,
                    handed_off: false,
                    stopped: false,
                },
            );
        }
    }

    fn settle(&mut self, request: (u16, u64)) {
        if self.held.remove(&request).is_some() {
            self.settled = true;
            self.touched = self.now;
        }
    }

    fn reply(&mut self, request: (u16, u64)) {
        if self.held.get(&request).is_some_and(|held| !held.handed_off) {
            self.settle(request);
        }
    }

    fn handoff(&mut self, request: (u16, u64)) {
        if let Some(held) = self.held.get_mut(&request) {
            held.handed_off = true;
            if held.stopped {
                self.settle(request);
            }
        }
    }

    fn stop(&mut self, request: (u16, u64)) {
        if let Some(held) = self.held.get_mut(&request) {
            held.stopped = true;
            if held.handed_off {
                self.settle(request);
            }
        }
    }

    fn advance(&mut self, seconds: u64) {
        self.now += seconds;
        let (now, idle) = (self.now, RECENT_IDLE.as_secs());
        self.held
            .retain(|_, held| held.tracked || now - held.noted < idle);
        if now - self.touched >= idle {
            self.settled = false;
            self.held.retain(|_, held| !held.tracked);
        }
    }

    fn close(&mut self, channel: u16) {
        self.held
            .retain(|request, held| request.0 != channel || held.tracked || held.handed_off);
    }
}

async fn drive(order: &StepOrder, owner: &RouteIdentity, model: &mut PositionModel, op: Op) {
    let edit = |channel, corr| {
        let step = CallStep::new("msg", 0, vec![], vec![]);
        frame_on(channel, corr, body("edit", json!({}), &step))
    };
    match op {
        Op::Refuse(channel, corr) => {
            let malformed = json!({"message_id":"msg", "index":0, "earlier":[], "done":[3]});
            let incoming = frame_on(
                channel,
                corr,
                json!({"name":"edit", "arguments":{}, "step":malformed}),
            );
            assert!(matches!(
                order.admit(incoming, Some(owner)),
                Admission::Invalid(_, _)
            ));
            model.arrive((channel, corr), Some(false));
        }
        Op::Writer(channel, corr) => {
            assert!(matches!(
                order.admit(edit(channel, corr), Some(owner)),
                Admission::Ready(_)
            ));
            let registry = order.registry.lock().unwrap();
            assert!(registry.calls.contains_key(&(route_key(channel, 1), corr)));
            drop(registry);
            model.arrive((channel, corr), Some(true));
        }
        Op::PastLimit(channel, corr) | Op::PastEveryLimit(channel, corr) => {
            let every = matches!(op, Op::PastEveryLimit(..));
            // Fill the session's call limit with reads of another step, on a
            // route no sequence closes.
            let held = order.registry.lock().unwrap().calls.len();
            let fillers: Vec<u64> = (1000..).take(ACTIVE_CALLS_PER_SESSION - held).collect();
            for &filler in &fillers {
                let step = CallStep::new("fill", 0, vec![], vec![]);
                let incoming = frame_on(9, filler, body("read", json!({}), &step));
                assert!(matches!(
                    order.admit(incoming, Some(owner)),
                    Admission::Ready(_)
                ));
            }
            if every {
                let mut registry = order.registry.lock().unwrap();
                let other = StepKey(SessionKey::of(owner), "other".into());
                for filler in 0..(UNRECORDED - registry.unrecorded.len()) as u64 {
                    registry.unrecorded.insert(
                        (route_key(8, 1), filler),
                        Unrecorded {
                            step: other.clone(),
                            index: 0,
                            touched: Instant::now(),
                            handoff: Handoff::default(),
                            tool: Tool::default(),
                            writes: false,
                        },
                    );
                }
            }
            assert!(matches!(
                order.admit(edit(channel, corr), Some(owner)),
                Admission::Ready(_)
            ));
            let mut registry = order.registry.lock().unwrap();
            let request = (route_key(channel, 1), corr);
            assert!(!registry.calls.contains_key(&request));
            assert_eq!(registry.unrecorded.contains_key(&request), !every);
            registry
                .unrecorded
                .retain(|request, _| request.0 != route_key(8, 1));
            drop(registry);
            for filler in fillers {
                order.terminal_reply(route_key(9, 1), filler);
            }
            model.arrive((channel, corr), (!every).then_some(false));
        }
        Op::Reply(channel, corr) => {
            order.terminal_reply(route_key(channel, 1), corr);
            model.reply((channel, corr));
        }
        Op::Handoff(channel, corr) => {
            let held = order.handoff(route_key(channel, 1), corr);
            assert_eq!(held, model.held.contains_key(&(channel, corr)));
            model.handoff((channel, corr));
        }
        Op::Stop(channel, corr) => {
            order.stopped_after_handoff(route_key(channel, 1), corr);
            model.stop((channel, corr));
        }
        Op::Touch => {
            let step = CallStep::new("msg", 5, vec![], vec![]);
            let incoming = frame_on(1, 50, body("read", json!({}), &step));
            assert!(matches!(
                order.admit(incoming, Some(owner)),
                Admission::Ready(_)
            ));
            order.terminal_reply(route_key(1, 1), 50);
            model.touched = model.now;
        }
        Op::Advance(seconds) => {
            tokio::time::advance(Duration::from_secs(seconds)).await;
            order.registry.lock().unwrap().expire(Instant::now());
            model.advance(seconds);
        }
        Op::CloseRoute(channel) => {
            order.close_route(route_key(channel, 1)).unwrap();
            model.close(channel);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn every_path_keeps_the_position_finished_rule() {
    use Op::*;
    let sequences: &[(&str, &[Op])] = &[
        (
            "a writer past the limit after a refusal",
            &[Refuse(1, 1), Reply(1, 1), PastLimit(1, 2), Reply(1, 2)],
        ),
        (
            "a writer past every limit after a refusal",
            &[
                Refuse(1, 1),
                Reply(1, 1),
                PastEveryLimit(1, 2),
                Reply(1, 2),
                Writer(1, 3),
                Reply(1, 3),
            ],
        ),
        (
            "a refused retry beside a tracked writer",
            &[Writer(1, 1), Refuse(1, 2), Reply(1, 2), Reply(1, 1)],
        ),
        (
            "a handed-off writer past the limit outlives a tracked retry",
            &[
                PastLimit(1, 1),
                Handoff(1, 1),
                Reply(1, 1),
                Writer(1, 2),
                Reply(1, 2),
                Stop(1, 1),
            ],
        ),
        (
            "a stop seen before the handoff",
            &[Writer(1, 1), Stop(1, 1), Handoff(1, 1), Reply(1, 1)],
        ),
        (
            "a writer past the limit expires while the step stays fresh",
            &[
                Refuse(1, 1),
                Reply(1, 1),
                PastLimit(1, 2),
                Advance(40),
                Touch,
                Advance(25),
                Reply(1, 2),
                Advance(60),
            ],
        ),
        (
            "a tracked writer expires with its step",
            &[
                Refuse(1, 1),
                Reply(1, 1),
                Writer(1, 2),
                Advance(60),
                Reply(1, 2),
            ],
        ),
        (
            "a closed route drops a writer past the limit",
            &[
                Refuse(1, 1),
                Reply(1, 1),
                PastLimit(2, 2),
                CloseRoute(2),
                Refuse(1, 3),
                Reply(1, 3),
            ],
        ),
        (
            "a closed route keeps a handed-off writer",
            &[
                Refuse(1, 1),
                Reply(1, 1),
                PastLimit(2, 2),
                Handoff(2, 2),
                CloseRoute(2),
                Reply(2, 2),
                Stop(2, 2),
            ],
        ),
    ];
    let owner = identity("runner");
    let key = StepKey(SessionKey::of(&owner), "msg".into());
    for (name, ops) in sequences {
        let order = StepOrder::default();
        let mut model = PositionModel::default();
        for (at, &op) in ops.iter().enumerate() {
            drive(&order, &owner, &mut model, op).await;
            let registry = order.registry.lock().unwrap();
            let expected = model.finished();
            assert_eq!(
                registry.position_finished(&key, 0),
                expected,
                "{name}: finished after step {at} {op:?}"
            );
            // The admission gate applies the same rule to a writer after it.
            assert_eq!(
                registry.ready(&key, &[0], true),
                expected,
                "{name}: gate after step {at} {op:?}"
            );
        }
    }
}

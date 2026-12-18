use super::*;
use crate::subc::{control_flags, test_support, FrameType, PhaseTrace};
use serde_json::json;
use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};

fn identity(session: &str) -> RouteIdentity {
    let (_, root) = test_support::test_root("step-order");
    let mut identity = test_support::route_identity(&root, session);
    Arc::get_mut(&mut identity.0).unwrap().role = RouteRole::ToolProviderV1;
    identity
}

fn body(name: &str, args: Value, step: &CallStep) -> Value {
    call::step_body(json!({"name": name, "arguments": args}), step).unwrap()
}

fn frame(corr: u64, body: Value) -> DecodedFrame {
    DecodedFrame {
        frame: Frame::build(
            FrameType::Request,
            control_flags(),
            1,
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

fn admit(
    order: &StepOrder,
    owner: &RouteIdentity,
    corr: u64,
    name: &str,
    args: Value,
    step: CallStep,
) -> Admission {
    order.admit(frame(corr, body(name, args, &step)), Some(owner))
}

fn poll_ready(order: &StepOrder) -> Poll<u64> {
    pin!(order.next_ready())
        .poll(&mut Context::from_waker(Waker::noop()))
        .map(|decoded| decoded.frame.header.corr)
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
                    changes_files(name, &Value::Null).is_some(),
                    "classify catalog tool {name}"
                );
            }
        }
    }
    for (name, args, writes) in [
        ("apply_patch", json!({}), true),
        ("patch", json!({}), true),
        ("ast_grep_replace", json!({"dryRun":true}), false),
        ("ast_replace", json!({"dryRun":false}), true),
        ("aft_safety", json!({"op":"undo"}), true),
        ("safety", json!({"op":"restore"}), true),
        ("safety", json!({"op":"checkpoint"}), false),
        ("bash_watch", json!({}), false),
        ("bash", json!({"background":true}), true),
    ] {
        assert_eq!(changes_files(name, &args), Some(writes), "{name} {args}");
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
        order.shell_started(route_key(1, 1), corr);
        assert!(poll_ready(&order).is_pending());
        order.finish(route_key(1, 1), corr);
        assert_eq!(poll_ready(&order), Poll::Ready(corr + 1));
    }
    order.shell_started(route_key(1, 1), 3);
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
async fn bound_releases_a_read_missing_an_earlier_position_while_a_write_overlaps() {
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
    let owner = test_support::route_identity(&root, "runner");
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
    let writer = frame(1, json!({}));
    assert!(matches!(
        StepOrder::register(
            &mut order.registry.lock().unwrap(),
            writer,
            &owner,
            CallStep::new("msg", 0, vec![], vec![]),
            true,
            false,
            None,
            true
        ),
        Admission::Ready(_)
    ));
    let reader = frame(3, json!({}));
    assert!(matches!(
        StepOrder::register(
            &mut order.registry.lock().unwrap(),
            reader,
            &owner,
            CallStep::new("msg", 2, vec![0, 1], vec![]),
            false,
            false,
            None,
            true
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
    order.shell_started(route_key(1, 1), 1);
    assert_eq!(poll_ready(&order), Poll::Ready(2));
}

#[tokio::test(start_paused = true)]
async fn step_order_overflow_runs_without_tracking_at_session_and_global_caps() {
    let owner = identity("busy");
    let order = StepOrder::default();
    for corr in 0..=16 {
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
            corr < 16,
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
    assert!(matches!(
        admit(
            order,
            owner,
            2,
            "read",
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
            "read",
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

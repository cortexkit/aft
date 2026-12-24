//! Build-server jobs wait longer than other calls for earlier writers.

use super::build_job::JOB_MAX_WAIT;
use super::tests::{admit, body, frame, identity, only_wait_log, poll_ready};
use super::*;
use crate::subc::stop_session::key_for_route;
use serde_json::json;
use std::task::Poll;

const JOB: u64 = 2;

fn local() -> Value {
    json!({"command": "slow writer"})
}

fn job() -> Value {
    json!({"command": "cargo test", "runon": "linux"})
}

fn job_step() -> CallStep {
    CallStep::new("msg", 1, vec![0], vec![])
}

fn earlier(order: &StepOrder, owner: &RouteIdentity, name: &str, args: Value) {
    let step = CallStep::new("msg", 0, vec![], vec![]);
    assert!(matches!(
        admit(order, owner, 1, name, args, step),
        Admission::Ready(_)
    ));
}

fn wait_as(order: &StepOrder, owner: &RouteIdentity, corr: u64, name: &str, args: Value) {
    assert!(matches!(
        admit(order, owner, corr, name, args, job_step()),
        Admission::Wait
    ));
}

/// A keyed job whose key was looked up and found new.
fn wait_keyed(order: &StepOrder, owner: &RouteIdentity) -> LedgerCall {
    let mut call = body("bash", job(), &job_step());
    call["call_key"] = json!("job");
    let ledger = LedgerCall {
        key: super::super::tool_provider::LedgerEdge::key(owner, "job"),
        digest: "digest".into(),
        scope: None,
    };
    let check = order.begin_key_check(frame(JOB, call), owner, ledger.clone());
    order.key_checked(&check.ok().unwrap(), Ok(None));
    assert!(poll_ready(order).is_pending());
    ledger
}

#[tokio::test(start_paused = true)]
async fn a_job_starts_after_a_five_second_writer_and_a_local_call_still_after_two() {
    let order = StepOrder::default();
    let owner = identity("runner");
    earlier(&order, &owner, "bash", local());
    order.shell_started(route_key(1, 1), 1, false, "bash-1");
    wait_as(&order, &owner, JOB, "bash", job());
    wait_as(&order, &owner, 3, "bash", local());
    tokio::time::advance(MAX_WAIT - Duration::from_millis(1)).await;
    assert!(poll_ready(&order).is_pending());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(poll_ready(&order), Poll::Ready(3));
    wait_log::take_logs();
    assert!(poll_ready(&order).is_pending());

    tokio::time::advance(Duration::from_secs(3)).await;
    assert!(poll_ready(&order).is_pending());
    order.terminal_reply(route_key(1, 1), 1);
    let started = order.next_ready().await;
    assert_eq!(started.frame.header.corr, JOB);
    assert!(order.overtaken_calls(route_key(1, 1), JOB).is_empty());
    let report = only_wait_log();
    assert!(report.contains("waited_ms=5000 release=ready "), "{report}");
    // The hold does not use up the startup and database budgets that follow.
    let trace = started.phase_trace;
    assert_eq!(trace.step_wait(), Duration::from_secs(5));
    assert_eq!(
        trace.wait_budget_start() - trace.received_at(),
        Duration::from_secs(5)
    );
}

#[tokio::test(start_paused = true)]
async fn a_job_goes_on_after_sixty_seconds_and_names_what_it_overtook() {
    let order = StepOrder::default();
    let owner = identity("runner");
    earlier(&order, &owner, "bash", local());
    order.shell_started(route_key(1, 1), 1, false, "bash-1");
    wait_as(&order, &owner, JOB, "bash", job());
    tokio::time::advance(JOB_MAX_WAIT - Duration::from_millis(1)).await;
    assert!(poll_ready(&order).is_pending());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(poll_ready(&order), Poll::Ready(JOB));
    let report = only_wait_log();
    assert!(
        report
            .contains("waited_ms=60000 release=deadline blockers=[0:bash:writes:foreground:local"),
        "{report}"
    );

    let calls = order.overtaken_calls(route_key(1, 1), JOB);
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].is_finished());
    // A job sent to the background answers before its folder is copied.
    order.terminal_reply(route_key(1, 1), JOB);
    tokio::time::advance(Duration::from_secs(30)).await;
    assert!(poll_ready(&order).is_pending());
    order.terminal_reply(route_key(1, 1), 1);
    assert!(calls[0].is_finished());
    assert!(order.registry.lock().unwrap().overtaken.is_empty());
}

#[tokio::test(start_paused = true)]
async fn a_job_waits_long_only_for_earlier_calls_that_may_change_files() {
    let owner = identity("runner");
    let returning = json!({"command": "make", "runon": "linux", "return_paths": ["out"]});
    for (name, args, limit) in [
        ("edit", json!({}), JOB_MAX_WAIT),
        ("bash", returning.clone(), JOB_MAX_WAIT),
        ("read", json!({}), MAX_WAIT),
        ("bash", job(), MAX_WAIT),
    ] {
        let order = StepOrder::default();
        earlier(&order, &owner, name, args.clone());
        // Returned files are written here, so this job also waits for readers.
        wait_as(&order, &owner, JOB, "bash", returning.clone());
        tokio::time::advance(limit - Duration::from_millis(1)).await;
        assert!(poll_ready(&order).is_pending(), "{name} {args}");
        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(poll_ready(&order), Poll::Ready(JOB), "{name} {args}");
        assert_eq!(
            order.overtaken_calls(route_key(1, 1), JOB).len(),
            usize::from(limit == JOB_MAX_WAIT),
            "{name} {args}"
        );
    }

    let order = StepOrder::default();
    earlier(&order, &owner, "bash", json!({"background": true}));
    wait_as(&order, &owner, JOB, "bash", job());
    order.shell_started(route_key(1, 1), 1, true, "bash-1");
    assert_eq!(poll_ready(&order), Poll::Ready(JOB));
}

#[tokio::test(start_paused = true)]
async fn a_job_leaves_a_caller_with_a_short_deadline_time_for_the_answer() {
    let order = StepOrder::default();
    let owner = identity("runner");
    earlier(&order, &owner, "edit", json!({}));
    let mut call = body("bash", job(), &job_step());
    call["deadline_ms"] = json!(crate::bash_background::persistence::unix_millis() + 40_000);
    assert!(matches!(
        order.admit(frame(JOB, call), Some(&owner)),
        Admission::Wait
    ));
    tokio::time::advance(Duration::from_secs(15)).await;
    assert!(poll_ready(&order).is_pending());
    tokio::time::advance(Duration::from_secs(10)).await;
    assert_eq!(poll_ready(&order), Poll::Ready(JOB));
}

#[tokio::test(start_paused = true)]
async fn a_long_waiting_job_can_be_stopped_withdrawn_and_cancelled() {
    let owner = identity("runner");
    for how in ["stop", "withdraw", "cancel"] {
        let order = StepOrder::default();
        earlier(&order, &owner, "edit", json!({}));
        let ledger = wait_keyed(&order, &owner);
        tokio::time::advance(Duration::from_secs(40)).await;
        assert!(poll_ready(&order).is_pending(), "{how}");
        match how {
            "stop" => {
                let stopped = order.stop_session(&key_for_route(&owner).unwrap());
                assert_eq!(stopped.len(), 1);
                assert_eq!(stopped[0].frame.frame.header.corr, JOB);
            }
            "withdraw" => {
                let claims = order.withdraw(&ledger.key, &owner.root, None);
                assert_eq!(claims.len(), 1);
                assert_eq!(claims[0].request.frame.header.corr, JOB);
            }
            _ => assert!(order.cancel(route_key(1, 1), JOB).is_some()),
        }
        let report = only_wait_log();
        assert!(report.contains("waited_ms=40000 release="), "{report}");
        order.terminal_reply(route_key(1, 1), 1);
        tokio::time::advance(JOB_MAX_WAIT).await;
        assert!(poll_ready(&order).is_pending(), "{how}: must not start");
    }
}

#[tokio::test(start_paused = true)]
async fn a_waiting_job_sends_keepalives_to_a_caller_that_asked_for_them() {
    let order = StepOrder::default();
    let mut owner = identity("runner");
    Arc::get_mut(&mut owner.0).unwrap().call_keepalive = true;
    // Another route of the same session, whose caller did not ask for them.
    let quiet = identity("runner");
    let sent = |order: &StepOrder, accept: bool| {
        let mut frames = Vec::new();
        order.send_keepalives(|frame| {
            frames.push(frame);
            accept
        });
        frames
    };
    earlier(&order, &owner, "edit", json!({}));
    wait_as(&order, &quiet, 3, "bash", job());
    wait_as(&order, &owner, JOB, "bash", job());
    tokio::time::advance(Duration::from_millis(29_999)).await;
    assert!(sent(&order, true).is_empty());
    tokio::time::advance(Duration::from_millis(1)).await;
    assert_eq!(
        sent(&order, false).len(),
        1,
        "tried again while the queue is full"
    );
    let frames = sent(&order, true);
    let [keepalive] = frames.as_slice() else {
        panic!("expected one keepalive, got {frames:?}")
    };
    assert_eq!(keepalive.header.ty, FrameType::Push);
    assert_eq!((keepalive.header.channel, keepalive.header.corr), (1, JOB));
    assert_eq!(
        keepalive.body,
        cortexkit_role_tool_provider::keepalive_body()
    );
    assert!(sent(&order, true).is_empty());
    order.terminal_reply(route_key(1, 1), 1);
    for _ in 0..2 {
        assert!(poll_ready(&order).is_ready());
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(sent(&order, true).is_empty(), "the job has left the gate");
}

#[tokio::test(start_paused = true)]
async fn jobs_and_other_waiting_calls_do_not_use_up_each_others_room() {
    let order = StepOrder::default();
    let owner = identity("busy");
    let wait = |corr: u64, args: Value| {
        let step = CallStep::new("msg", corr as u32, vec![0], vec![]);
        matches!(
            admit(&order, &owner, corr, "bash", args, step),
            Admission::Wait
        )
    };
    for corr in 1..=WAITERS_PER_SESSION as u64 {
        assert!(wait(corr, local()));
    }
    for corr in 100..=100 + WAITERS_PER_SESSION as u64 {
        assert!(wait(corr, job()), "job {corr}");
    }
    assert!(!wait(200, local()), "the other calls keep their limit");
}

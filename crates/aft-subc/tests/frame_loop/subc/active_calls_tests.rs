//! Call registration through terminal publication and cancellation wakeup tests.

use super::test_support::test_root;
use super::*;

/// A tool call's response task claims the call before it queues the
/// response and stops tracking it only afterwards, so the drain census
/// cannot report quiescence while a response is still on its way to the
/// writer. A Cancel that arrives in that window must leave the answer to
/// the response task; otherwise the corr would get two terminals.
#[test]
fn claimed_tool_call_stays_counted_until_its_response_is_queued() {
    let executor = Executor::new();
    let (_dir, root) = test_root("claimed-tool-call");
    let route = route_key(4, 2);
    let active: ActiveToolCalls = Arc::new(StdMutex::new(HashMap::new()));
    for corr in [5, 6] {
        active.lock().expect("active calls").insert(
            (route, corr),
            ActiveToolCall {
                root_id: root.clone(),
                stop_key: None,
                cancellation: JobCancellation::new(),
                detach_policy: RouteDetachPolicy::RetainForReplay,
                tool: "grep".to_string(),
                started_at: Instant::now(),
                request: super::test_support::test_request_meta(),
                answering: false,
            },
        );
    }
    let metrics = DispatchPathMetrics::new();
    let census = |active: &ActiveToolCalls| {
        drain::held_request_census(
            active,
            &PendingSubcResponses::default(),
            &metrics,
            &HashMap::new(),
            &HashMap::new(),
            &HashMap::new(),
            0,
            &persistence::DatabaseWaits::default(),
            &tool_provider::LedgerEdge::new().0,
        )
        .total()
    };

    assert!(claim_active_tool_call(&active, route, 5));
    assert!(!claim_active_tool_call(&active, route, 5), "one claimant");
    assert_eq!(census(&active), 2, "a claimed call is still held");
    assert!(
        cancel_active_tool_call(&active, &executor, route, 5, "test").is_none(),
        "a Cancel after the claim leaves the answer to the response task"
    );
    assert!(finish_active_tool_call(&active, route, 5));
    assert_eq!(census(&active), 1);

    // An unclaimed call is the Cancel's to answer, and its response task
    // then finds nothing to claim.
    assert!(cancel_active_tool_call(&active, &executor, route, 6, "test").is_some());
    assert!(!claim_active_tool_call(&active, route, 6));
    assert_eq!(census(&active), 0);
}

#[tokio::test]
async fn persistent_cancel_resolves_when_fired_before_await() {
    // The lost-wakeup guard: cancel() fires exactly once via notify_waiters()
    // (no stored permit). A waiter that registers AFTER the cancel must still
    // observe it via the flag; a waiter racing the cancel must still be woken.
    let signal = PersistentCancelSignal::new();
    signal.cancel();
    // Fired before we ever call cancelled() — must return immediately, not park.
    tokio::time::timeout(Duration::from_secs(30), signal.cancelled())
        .await
        .expect("cancelled() must resolve when cancel fired beforehand");

    // A fresh signal cancelled concurrently with an in-flight cancelled().
    let racing = PersistentCancelSignal::new();
    let racing_for_task = racing.clone();
    let waiter = tokio::spawn(async move { racing_for_task.cancelled().await });
    racing.cancel();
    tokio::time::timeout(Duration::from_secs(30), waiter)
        .await
        .expect("cancelled() must resolve when cancel races the await")
        .expect("waiter task panicked");
}

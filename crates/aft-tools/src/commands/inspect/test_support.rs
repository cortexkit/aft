use super::*;

/// Preserve nonblocking diagnostics while waiting for scanner completion
/// when the fixture does not exercise the interactive soft deadline.
#[doc(hidden)]
pub fn handle_inspect_warm_for_test(req: &RawRequest, ctx: &AppContext) -> Response {
    let phase_log = InspectPhaseLog::for_request(req.id.clone());
    handle_inspect_payload(
        req,
        ctx,
        None,
        false,
        false,
        &[],
        &[],
        &[],
        &[],
        false,
        Some(&phase_log),
        None,
        None,
        None,
        Vec::new(),
        None,
    )
}

/// Run the blocking inspect path when the fixture waits for producer progress
/// and needs a deadline only to catch a hang, not to enforce interactive latency.
#[doc(hidden)]
#[cfg(any(test, feature = "test-support"))]
pub fn handle_inspect_with_hang_budget_for_test(
    req: &RawRequest,
    ctx: &AppContext,
    hang_budget: Duration,
) -> Response {
    handle_inspect_tool_call_with_deadline(req, ctx, || {
        InspectRequestDeadline::new_at(hang_budget, INSPECT_TERMINAL_MARGIN, Instant::now())
    })
}

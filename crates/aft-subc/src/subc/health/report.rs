use super::{
    abbreviated_health_refusal, assemble_health_report_with_settings,
    budget_health_metrics_with_limits, App, DispatchPathMetrics, Executor, HashMap, HealthReport,
    HealthRollupCache, PendingBind, RouteChannel, HEALTH_METRICS_BUDGET_BYTES,
    HEALTH_REPLY_HARD_LIMIT_BYTES,
};
use crate::subc::settings::Session;
use serde_json::{json, Value};
use subc_protocol::session::HealthAnswer;

#[cfg(any(test, feature = "test-hooks"))]
pub fn build_health_report(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    dispatch_path_metrics: &DispatchPathMetrics,
    shared_app: &App,
) -> HealthReport {
    build_module_health_report(
        cache,
        executor,
        pending_binds,
        dispatch_path_metrics,
        shared_app,
        None,
    )
    .into_parts()
    .0
}

pub(in crate::subc) fn with_route_ownership_summary(answer: &mut HealthAnswer, summary: Value) {
    if let Some(Value::Object(metrics)) = answer.report_mut().metrics.as_mut() {
        metrics.insert("route_ownership_summary".into(), summary);
    }
    budget_answer(answer);
}

#[cfg(feature = "test-hooks")]
pub fn budget_health_report(report: &mut HealthReport) {
    budget_with_reserved_bytes(report, 0);
}

fn budget_answer(answer: &mut HealthAnswer) {
    let reserved = answer.causes().map_or(0, |causes| {
        b",\"causes\":".len() + serde_json::to_vec(causes).expect("causes serialize").len()
    });
    budget_with_reserved_bytes(answer.report_mut(), reserved);
}

fn budget_with_reserved_bytes(report: &mut HealthReport, reserved: usize) {
    let Some(Value::Object(mut metrics)) = report.metrics.take() else {
        return;
    };
    report.metrics = Some(json!({}));
    // Operator detail can repeat a long folder path when a saved indexing
    // folder moved. Shorten it if the envelope leaves no room for metrics.
    if serde_json::to_vec(report).map_or(usize::MAX, |bytes| bytes.len() + reserved)
        > HEALTH_METRICS_BUDGET_BYTES
    {
        if let Some(detail) = report.detail.as_mut() {
            *detail = abbreviated_health_refusal(detail);
        }
    }
    let envelope_bytes = serde_json::to_vec(report)
        .expect("health reply serializes")
        .len()
        - 2
        + reserved;
    budget_health_metrics_with_limits(
        &mut metrics,
        HEALTH_METRICS_BUDGET_BYTES.saturating_sub(envelope_bytes),
        HEALTH_REPLY_HARD_LIMIT_BYTES.saturating_sub(envelope_bytes),
    );
    report.metrics = Some(Value::Object(metrics));
}

pub(in crate::subc) fn build_module_health_report(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    dispatch_path_metrics: &DispatchPathMetrics,
    shared_app: &App,
    settings: Option<&Session>,
) -> HealthAnswer {
    let mut report = assemble_health_report_with_settings(
        cache,
        executor,
        pending_binds,
        dispatch_path_metrics,
        shared_app,
        crate::cold_build_limiter::progress::snapshot,
        settings,
    );
    budget_answer(&mut report);
    report
}

/// A test can supply fixed indexing progress and inspect the reply before its
/// metrics are fitted to the byte budget.
#[cfg(feature = "test-hooks")]
pub fn assemble_health_report(
    cache: &HealthRollupCache,
    executor: &Executor,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    dispatch_path_metrics: &DispatchPathMetrics,
    shared_app: &App,
    indexing_snapshot: impl FnOnce(u64) -> crate::cold_build_limiter::progress::Snapshot,
) -> HealthReport {
    assemble_health_report_with_settings(
        cache,
        executor,
        pending_binds,
        dispatch_path_metrics,
        shared_app,
        indexing_snapshot,
        None,
    )
    .into_parts()
    .0
}

use crate::context::{AppContext, RootHealthSnapshot};
use crate::data_layer::checkout::RefreshCounts;
use crate::data_layer::surfaces::DataCheckoutProbe;
use serde_json::{json, Value};

pub(super) fn root_findings_evidence(health: &RootHealthSnapshot, evidence: &Value) -> Value {
    json!({
        "project_root": health.project_root,
        "state": health.state,
        "cache_unavailable_reason": health.cache_unavailable_reason,
        "view_disk_full": health.view_disk_full,
        "suspended_domains": health.suspended_domains,
        "diagnostics_evidence": evidence,
    })
}

pub(super) fn refresh_counts(ctx: &AppContext) -> Option<RefreshCounts> {
    let DataCheckoutProbe::Bound(checkout) = ctx.probe_data_checkout()? else {
        return None;
    };
    checkout
        .checkout()
        .planes()
        .callgraph
        .then(|| checkout.checkout().refresh_counts())
}

pub fn health_failure_evidence(value: &Value) -> bool {
    match value {
        Value::Object(fields) => fields.iter().any(|(key, value)| {
            key != "callgraph_refresh"
                && ((health_failure_field(key) && health_nondefault(value))
                    || health_failure_evidence(value))
        }),
        Value::Array(rows) => rows.iter().any(health_failure_evidence),
        _ => false,
    }
}

pub(super) fn health_failure_field(key: &str) -> bool {
    key.contains("fail")
        || key.contains("error")
        || key.contains("refusal")
        || matches!(key, "loss_unrecovered" | "watch_lost_races_total")
}

pub(super) fn health_nondefault(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::Array(rows) => rows.iter().any(health_nondefault),
        Value::Object(fields) => fields.values().any(health_nondefault),
        Value::String(text) => !text.is_empty(),
        Value::Bool(true) => true,
    }
}

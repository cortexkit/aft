use std::collections::HashMap;

use crate::context::{AppContext, RootHealthSnapshot, RootHealthState};
use crate::data_layer::checkout::RefreshCounts;
use crate::data_layer::surfaces::DataCheckoutProbe;
use serde_json::{json, Value};

#[derive(Default)]
pub(super) struct RootEvidenceGaps {
    first_unavailable_at_ms: HashMap<String, u64>,
}

impl RootEvidenceGaps {
    pub(super) fn snapshot<'a>(
        &mut self,
        roots: impl Iterator<Item = (&'a RootHealthSnapshot, &'a Value)>,
        now_ms: u64,
    ) -> Vec<Value> {
        // Keep only gaps that are still present. A measured or removed root
        // must start a new grace period if its evidence goes missing again.
        let previous = std::mem::take(&mut self.first_unavailable_at_ms);
        roots
            .map(|(health, evidence)| {
                let mut row = json!({
                    "project_root": health.project_root,
                    "state": health.state,
                    "cache_unavailable_reason": health.cache_unavailable_reason,
                    "view_disk_full": health.view_disk_full,
                    "suspended_domains": health.suspended_domains,
                    "diagnostics_evidence": evidence,
                });
                if health.state == RootHealthState::Busy || !evidence.is_object() {
                    let first = *self
                        .first_unavailable_at_ms
                        .entry(health.project_root.clone())
                        .or_insert_with(|| {
                            previous
                                .get(&health.project_root)
                                .copied()
                                .unwrap_or(now_ms)
                        });
                    row["diagnostics_unavailable_elapsed_ms"] = json!(now_ms.saturating_sub(first));
                }
                row
            })
            .collect()
    }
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

pub(super) fn health_failure_evidence(value: &Value) -> bool {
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

#[cfg(test)]
mod tests {
    use super::super::{compact_health_root, reduce_health_root_details};
    use super::*;

    #[test]
    fn refresh_fallback_counters_survive_compaction_without_marking_a_root_failed() {
        let counts = json!(RefreshCounts::new_for_test(3, 1, 0));
        let mut root = json!({"callgraph_refresh": counts});
        assert!(!health_failure_evidence(&root));
        compact_health_root(&mut root);
        reduce_health_root_details(&mut root);
        assert_eq!(root["callgraph_refresh"], counts);
    }
}

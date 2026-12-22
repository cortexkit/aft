use super::*;

pub(super) fn record(metrics: &mut serde_json::Map<String, Value>, executor: &Executor) {
    metrics.insert(
        "durable_log".to_string(),
        crate::logging::durable_log_health(),
    );
    metrics.insert(
        "gh_speech".to_string(),
        json!({"unconfigured_binding_refusals_total": crate::gh_shim_speech::service::unconfigured_binding_refusals_total()}),
    );
    metrics.insert(
        "full_sync_fallbacks".to_string(),
        json!(aft_store::sync::full_sync_fallbacks()),
    );
    metrics.insert("sync_mode".to_string(), json!(aft_store::sync::mode()));
    metrics.insert(
        "memory_profile".to_string(),
        json!(crate::memory::profile::current_effective()),
    );
    if executor.try_actor_entries().is_some_and(|actors| {
        actors
            .into_iter()
            .any(|(_, ctx)| crate::local_secret::setting::enabled(&ctx.config()))
    }) {
        metrics.insert(
            "local_secret_authorization".into(),
            json!(crate::local_secret::authorization::health()),
        );
    }
}

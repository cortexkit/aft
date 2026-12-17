use super::super::*;
use subc_client_rs::config::CONFIG_GATE_CAPABILITY;
use subc_protocol::{
    scope::SCOPE_DESCRIBE_OP, session::MODULE_TO_SUBC_OP_CATALOG_UPDATE, ModuleHelloAckBody,
};

#[test]
fn fleet_health_bus_degrades_at_sixty_seconds_and_recovers() {
    let dependencies = Dependencies::default();
    let report_at = |secs: Option<u64>| {
        let mut report = HealthReport::ok();
        report.metrics = Some(json!({"bus": {}}));
        Dependencies::apply_conditions(
            dependencies.conditions_for(secs.map(Duration::from_secs)),
            &mut report,
        );
        report
    };
    let before = report_at(Some(59));
    assert_eq!(before.status, HealthStatus::Ok);
    assert_eq!(before.detail, None);
    let after = report_at(Some(60));
    assert_eq!(after.status, HealthStatus::Degraded);
    assert_eq!(after.metrics.unwrap()["bus"]["reason"], "bus_unreachable");
    let reconnected = report_at(None);
    assert_eq!(reconnected.status, HealthStatus::Ok);
    assert_eq!(reconnected.detail, None);
}

#[test]
fn fleet_health_checks_only_features_used_in_the_current_mode() {
    let ack = ModuleHelloAckBody {
        negotiated_ver: subc_protocol::PROTOCOL_VERSION,
        subc_ops: [MODULE_TO_SUBC_OP_CATALOG_UPDATE, SCOPE_DESCRIBE_OP]
            .map(str::to_owned)
            .into(),
        subc_capabilities: vec![CONFIG_GATE_CAPABILITY.into()],
        storage: None,
        machine_id: None,
        resume_token: None,
    };
    let missing = |deps: Dependencies| {
        deps.conditions()
            .filter_map(|condition| match condition {
                Condition::MissingDaemonFeature(feature) => Some(feature.name),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        missing(Dependencies::from_hello_ack(Some(&ack), false)),
        [subc_control::ops::SCOPE_WATCH]
    );
    assert_eq!(
        missing({
            let mut deps = Dependencies::from_hello_ack(Some(&ack), true);
            deps.agent_commands = true;
            deps
        }),
        [
            subc_control::ops::SCOPE_WATCH,
            AGENT_COMMANDS_OP,
            PROJECT_SETTINGS_CAPABILITY
        ]
    );
}

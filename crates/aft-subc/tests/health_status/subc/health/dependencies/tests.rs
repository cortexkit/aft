use super::super::*;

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

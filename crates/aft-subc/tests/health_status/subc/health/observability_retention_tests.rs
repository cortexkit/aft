use super::*;

#[test]
fn inactive_background_event_windows_are_pruned_but_live_windows_remain() {
    let (_dir, root) = crate::subc::test_support::test_root("bg-observability-prune");
    let metrics = DispatchPathMetrics::new();
    let start = Instant::now();
    metrics.record_bg_event_at(&root, "inactive", BgEventKind::ArmHit, start);
    metrics.record_bg_event_at(&root, "active", BgEventKind::ArmHit, start);
    let now = start + BG_OBSERVABILITY_INTERVAL;
    metrics.record_bg_event_at(&root, "recent", BgEventKind::ArmHit, now);
    let subscriptions = HashMap::from([(
        (
            root.clone(),
            crate::subc::test_support::route_identity(&root, "active").task_identity(),
        ),
        std::collections::HashSet::from([super::super::route_key(42, 1)]),
    )]);
    metrics.prune_bg_event_records(&subscriptions, now);
    let events = metrics.bg_events.lock().unwrap();
    assert_eq!(events.len(), 2);
    assert!(events.keys().all(|key| key.session != "inactive"));
}

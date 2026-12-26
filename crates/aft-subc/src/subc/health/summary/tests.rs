use super::{super::index_planes, *};
use serde_json::json;

#[test]
fn health_summary_rollup_names_the_interrupted_work() {
    let tracker = index_planes::IndexPlaneOutageTracker::default();
    let no_store = DataStoreFailedRoots::default();
    let options = [
        (Some(MeaningOff::NoModel), "model isn't installed"),
        (Some(MeaningOff::UnusableGraphics), "graphics can't run it"),
        (
            Some(MeaningOff::EngineNotInstalled),
            "Local AI Engine isn't installed",
        ),
        (None, "preparing indexes"),
    ];
    for (meaning, expected) in options {
        let actual = rollup(false, false, &no_store, &[], false, meaning, true)
            .unwrap()
            .text();
        assert!(actual.contains(expected), "{actual}");
        assert_valid_text(actual);
    }
    for plane in ["text index", "search by meaning", "call graph"] {
        let mut counts = index_planes::IndexPlaneCounts::default();
        match plane {
            "text index" => &mut counts.search_index,
            "search by meaning" => &mut counts.semantic_index,
            _ => &mut counts.callgraph_store,
        }
        .add(None, true, false, || "private/path/to/cause");
        tracker.observe(&index_planes::IndexPlaneCounts::default(), 0);
        assert!(tracker.observe(&counts, 0).is_empty());
        let outages = tracker.observe(&counts, index_planes::INDEX_PLANE_OUTAGE_MS + 1);
        let actual = rollup(false, false, &no_store, &outages, true, None, true)
            .unwrap()
            .text();
        assert!(
            actual.contains(plane) && actual.contains("over an hour"),
            "{actual}"
        );
        assert!(!actual.contains("private/path"));
        assert_valid_text(actual);
    }
    for (full, moved, store, busy, expected) in [
        (true, true, 1, true, "disk is full"),
        (false, true, 1, true, "saved folder"),
        (false, false, 1, true, "couldn't update its index"),
        (false, false, 0, true, "too busy"),
    ] {
        let failed = DataStoreFailedRoots {
            count: store,
            ..Default::default()
        };
        let actual = rollup(full, moved, &failed, &[], busy, None, true)
            .unwrap()
            .text();
        assert!(actual.contains(expected), "{actual}");
        assert_valid_text(actual);
    }
    let newer = DataStoreFailedRoots {
        count: 1,
        needs_newer_reader: true,
        ..Default::default()
    };
    let actual = rollup(false, false, &newer, &[], false, None, true)
        .unwrap()
        .text();
    assert!(actual.contains("made by a newer version"));
    assert_valid_text(actual);
}

#[test]
fn health_summary_prefers_outages_to_notices_and_leaves_the_report_verdict_alone() {
    use subc_protocol::session::HealthStatus;

    let mut snapshot = HealthDiagnosticRollup::unavailable();
    let ok = json!({"status": "ok"});
    let mut report = HealthReport::ok();
    report.status = snapshot.status.clone();
    report.detail = Some("operator-only /project/private".into());
    finish(&mut report, &snapshot, &ok, false, true, None, None);
    let first = report.summary.as_deref().unwrap();
    assert!(first.contains("first health check"));
    assert_valid_text(first);
    assert_eq!(report.status, HealthStatus::Degraded);
    assert_eq!(
        report.detail.as_deref(),
        Some("operator-only /project/private")
    );

    snapshot.summary_reason = None;
    snapshot.status = HealthStatus::Ok;
    let both = |gap: &serde_json::Value, dependency, settings| {
        current_reason(&snapshot, gap, false, true, dependency, settings, true)
            .unwrap()
            .text()
    };
    let confirmed = json!({"status": "degraded", "reason": "retry_overflow"});
    let unconfirmed = json!({"status": "degraded", "reason": "watch_gap_persistence_unconfirmed"});
    for (actual, expected) in [
        (
            both(&confirmed, Some(Reason::BusUnavailable), None),
            "may have missed",
        ),
        (
            both(&unconfirmed, Some(Reason::BusUnavailable), None),
            "checking whether it missed",
        ),
        (
            both(&ok, Some(Reason::BusUnavailable), None),
            "results of background commands",
        ),
        (
            both(&ok, Some(Reason::CortexKitTooOld), None),
            "need a newer CortexKit",
        ),
        (
            both(&ok, None, Some(Reason::SettingsFileUnread)),
            "can't use its settings file",
        ),
        (
            both(&ok, None, Some(Reason::SettingsEntriesSkipped)),
            "settings it could recover",
        ),
        (
            both(&ok, None, Some(Reason::SettingsApprovalPending)),
            "Agents can't write on GitHub",
        ),
    ] {
        assert!(actual.contains(expected), "{actual}");
        assert_valid_text(actual);
    }
    assert_eq!(
        current_reason(&snapshot, &ok, false, false, None, None, false),
        None
    );
    let pending = current_reason(
        &snapshot,
        &ok,
        false,
        true,
        None,
        Some(Reason::SettingsApprovalPending),
        false,
    )
    .unwrap()
    .text();
    assert!(pending.contains("wait for your approval"));
    assert_valid_text(pending);

    snapshot.storage_disk = vec![storage_disk::Observation {
        path: "/secret".into(),
        state: storage_disk::State::Low(0),
    }]
    .into();
    let low = current_reason(&snapshot, &ok, true, true, None, None, true)
        .unwrap()
        .text();
    assert!(low.contains("Little space") && !low.contains("/secret"));
    assert_valid_text(low);
}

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
            .first()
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
            .first()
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
            .first()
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
        .first()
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
    let causes = finish(&mut report, &snapshot, &ok, false, true, &[], None).unwrap();
    let codes: Vec<_> = causes
        .as_slice()
        .iter()
        .map(|cause| cause.code.as_str())
        .collect();
    assert_eq!(codes, ["first_check_pending", "indexes_preparing"]);
    let first = report.summary.as_deref().unwrap();
    assert!(first.contains("first health check"));
    assert_valid_text(first);
    assert_eq!(report.status, HealthStatus::Degraded);
    assert_eq!(
        report.detail.as_deref(),
        Some("operator-only /project/private")
    );

    snapshot.summary_reasons.clear();
    snapshot.status = HealthStatus::Ok;
    let both = |gap: &serde_json::Value, dependency: Option<Reason>, settings| {
        current_reasons(
            &snapshot,
            gap,
            false,
            true,
            dependency.as_slice(),
            settings,
            false,
            true,
        )
        .first()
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
            "leaves out some settings",
        ),
        (
            both(&ok, None, Some(Reason::SettingsApprovalPending)),
            "Agents can't write on GitHub",
        ),
    ] {
        assert!(actual.contains(expected), "{actual}");
        assert_valid_text(actual);
    }
    assert!(current_reasons(&snapshot, &ok, false, false, &[], None, false, false).is_empty());
    let pending = current_reasons(
        &snapshot,
        &ok,
        false,
        true,
        &[],
        Some(Reason::SettingsApprovalPending),
        true,
        false,
    )
    .first()
    .unwrap()
    .text();
    assert!(pending.contains("wait for your approval"));
    assert_valid_text(pending);

    snapshot.storage_disk = vec![storage_disk::Observation {
        path: "/secret".into(),
        state: storage_disk::State::Low(0),
    }]
    .into();
    let low = current_reasons(&snapshot, &ok, true, true, &[], None, false, true)
        .first()
        .unwrap()
        .text();
    assert!(low.contains("Little space") && !low.contains("/secret"));
    assert_valid_text(low);
}

#[test]
fn health_summary_checks_every_reason_against_the_catalog_and_prioritizes_the_wire_list() {
    use Reason::*;
    let all = [
        DatabaseDamaged,
        DatabasePartDamaged,
        DiskFull,
        WatchGap,
        WatchGapUnconfirmed,
        BusUnavailable,
        SavedFolderMoved,
        IndexNeedsUpdate,
        IndexFailed,
        CortexKitTooOld,
        TextIndexOutage,
        MeaningIndexOutage,
        CallGraphOutage,
        LowDiskSpace,
        FirstHealthCheck,
        BusyHealthCheck,
        SettingsFileUnread,
        SettingsEntriesSkipped,
        GitHubBotsUnavailable,
        SettingsApprovalPending,
        MeaningNeedsModel,
        MeaningUnsupportedGraphics,
        MeaningNeedsEngine,
        PreparingIndexes,
    ];
    let list = super::super::causes::HEALTH_CAUSES.to_list();
    let values = ReasonValues {
        projects: 2,
        free: 4096,
        settings: Value::names(["bash.env.X"], 1),
    };
    let mut seen = std::collections::BTreeSet::new();
    for reason in all {
        let cause = reason.cause(&values);
        list.allows(&cause).unwrap();
        assert!(seen.insert(cause.code));
        assert_valid_text(reason.text());
    }
    assert_eq!(
        list.causes.len(),
        seen.len() + 6,
        "six additional startup codes"
    );
    assert!(IndexNeedsUpdate
        .text()
        .ends_with("Run `ck setup --with aft`."));

    let mut rollup = HealthDiagnosticRollup::unavailable();
    rollup.summary_reasons = vec![
        IndexNeedsUpdate,
        DiskFull,
        SavedFolderMoved,
        IndexFailed,
        TextIndexOutage,
        MeaningIndexOutage,
        CallGraphOutage,
        PreparingIndexes,
    ];
    rollup.failed_projects = 2;
    let gap = json!({"status":"degraded"});
    let mut report = HealthReport::ok();
    let causes = finish(
        &mut report,
        &rollup,
        &gap,
        true,
        true,
        &[BusUnavailable, CortexKitTooOld],
        None,
    )
    .unwrap();
    let answer = subc_protocol::session::HealthAnswer::new(report).with_causes(Some(causes));
    let wire = serde_json::to_value(answer).unwrap();
    assert_eq!(wire["summary"], DiskFull.text());
    assert_eq!(
        wire["causes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|cause| cause["code"].as_str().unwrap())
            .collect::<Vec<_>>(),
        [
            "search_paused_disk_full",
            "command_message_missed",
            "command_results_delayed",
            "saved_folder_moved",
            "index_from_newer_version",
            "index_update_failed",
            "service_too_old",
            "text_index_late",
        ]
    );
    assert_eq!(wire["causes"][5]["values"], json!({"projects":2}));
    let legacy: subc_protocol::session::ModuleControlResponse =
        serde_json::from_value(wire).unwrap();
    assert_eq!(
        legacy.health_report().unwrap().summary.as_deref(),
        Some(DiskFull.text())
    );
}

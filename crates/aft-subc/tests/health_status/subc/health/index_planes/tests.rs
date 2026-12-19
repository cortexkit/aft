use super::super::*;
use aft_engine::feature_status::cause;

#[test]
fn index_plane_counts_keep_all_status_buckets() {
    let mut counts = StatusCounts::default();
    for status in [
        Some("ready"),
        Some("refreshing"),
        Some("building"),
        Some("off"),
        Some(crate::semantic_admission::NOT_OPENED_LABEL),
        Some("disabled"),
        Some("degraded"),
        Some("backend_unavailable"),
        None,
    ] {
        counts.add(status, true, false, || "unused");
    }
    assert_eq!(
        json!(counts),
        json!({"ready": 2, "building": 1, "unavailable": 3, "off": 2, "disabled": 1})
    );
}

#[test]
fn index_plane_outage_reports_the_most_common_reason_per_plane() {
    let tracker = IndexPlaneOutageTracker::default();
    let mut counts = IndexPlaneCounts::default();
    let disk = crate::data_layer::surfaces::reason::DISK_FULL;
    for reason in [disk, cause::RUNTIME_NOT_OBSERVED, disk] {
        counts
            .search_index
            .add(Some("unavailable"), true, false, || reason);
    }
    counts
        .callgraph_store
        .add(Some("off"), true, false, || "git_identity_unavailable");
    counts
        .semantic_index
        .add(Some("disabled"), false, false, || unreachable!());

    assert!(tracker.observe(&counts, 0).is_empty());
    let outages = tracker.observe(&counts, INDEX_PLANE_OUTAGE_MS + 1);
    let evidence = outages
        .iter()
        .map(|outage| {
            (
                outage.plane,
                outage.root_count,
                outage.reason,
                outage.reason_count,
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        evidence,
        [
            ("trigram", 3, disk, 2),
            ("callgraph", 1, "git_identity_unavailable", 1),
        ]
    );
    assert_eq!(
        outages[0].summary(),
        "Text search has not been ready on any open project for over an hour (most common reason: disk_full)."
    );
    assert_eq!(
        outages[1].summary(),
        "The call graph has not been ready on any open project for over an hour (most common reason: git_identity_unavailable)."
    );
}

#[test]
fn index_plane_outage_requires_a_new_interval_after_progress_or_no_enabled_roots() {
    let at = |status, enabled, unmeasured| {
        let mut counts = IndexPlaneCounts::default();
        counts
            .semantic_index
            .add(status, enabled, unmeasured, || cause::RUNTIME_NOT_OBSERVED);
        counts
    };
    for restored in [
        at(Some("building"), true, false),
        at(Some("refreshing"), true, false),
        at(Some("disabled"), false, false),
        IndexPlaneCounts::default(),
    ] {
        let tracker = IndexPlaneOutageTracker::default();
        let stalled = at(Some("off"), true, false);
        let mut now = 10;
        assert!(tracker.observe(&stalled, now).is_empty());
        now += INDEX_PLANE_OUTAGE_MS + 1;
        assert_eq!(tracker.observe(&stalled, now).len(), 1);
        assert!(tracker.observe(&restored, now + 1).is_empty());
        assert!(tracker.observe(&stalled, now + 2).is_empty());
    }

    let tracker = IndexPlaneOutageTracker::default();
    let unknown = at(None, true, true);
    assert!(tracker.observe(&unknown, 0).is_empty());
    let stalled = at(Some("off"), true, false);
    assert!(tracker
        .observe(&stalled, INDEX_PLANE_OUTAGE_MS + 1)
        .is_empty());
}

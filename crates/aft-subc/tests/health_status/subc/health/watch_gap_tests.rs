#[test]
fn retry_overflow_health_keeps_evictions_separate_and_clears_after_ack() {
    use crate::db::bash_watches::*;
    use crate::task_watch_lines::{LineBatch, RetryGap};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let conn = crate::db::open(&path).unwrap();
    let batch = LineBatch {
        retry_gap: Some(RetryGap {
            reason: "retry_overflow".into(),
            dropped_notifications: 3,
            known_missing_occurrences: 1,
            ..Default::default()
        }),
        version: Some(5),
        ..Default::default()
    };
    let row = BashPatternWatchRow {
        harness: "opencode".into(),
        session_id: "session".into(),
        task_id: "task".into(),
        watch_id: "watch".into(),
        pattern_kind: "substring".into(),
        pattern: "READY".into(),
        once: false,
        each_line: false,
        match_batch: Some(serde_json::to_string(&batch).unwrap()),
        created_at: 0,
        stdout_offset: 0,
        stderr_offset: 0,
        pty_offset: 0,
        scanning: true,
        pending_match: true,
        match_text: Some("watch delivery gap".into()),
        match_offset: Some(5),
        match_context: None,
    };
    upsert_delivery_gap(&conn, &row).unwrap();
    let (gaps, missing, uncertain) = watch_gap_health_for(&conn);
    assert_eq!((gaps, missing, uncertain), (1, 1, false));
    let health = aft_subc::testing::health_status::health_from_census(gaps, missing, uncertain, 0);
    assert_eq!(health["status"], "degraded");
    assert_eq!(health["reason"], "retry_overflow");
    assert_eq!(health["outstanding_watch_gaps"], 1);
    assert_eq!(health["known_missing_occurrences"], 1);
    assert!(health["evicted_transport_copies_total"].is_u64());
    acknowledge_delivery(
        &conn,
        "opencode",
        "session",
        "task",
        "watch",
        5,
        batch.retry_gap.as_ref(),
    )
    .unwrap();
    delete_delivery_gap(&conn, "opencode", "session", "task", "watch").unwrap();
    let (gaps, missing, uncertain) = watch_gap_health_for(&conn);
    let cleared = aft_subc::testing::health_status::health_from_census(gaps, missing, uncertain, 0);
    assert_eq!(cleared["status"], "ok");
    assert!(cleared["reason"].is_null());
    assert_eq!(cleared["outstanding_watch_gaps"], 0);
    assert_eq!(cleared["known_missing_occurrences"], 0);
    let unconfirmed = aft_subc::testing::health_status::health_from_census(0, 0, true, 1);
    assert_eq!(unconfirmed["status"], "degraded");
    assert_eq!(unconfirmed["reason"], "watch_gap_persistence_unconfirmed");
}

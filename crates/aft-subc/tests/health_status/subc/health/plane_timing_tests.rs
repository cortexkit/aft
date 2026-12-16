use super::*;

#[test]
fn plane_timing_tracks_build_entry_and_progress_changes() {
    let cache = HealthRollupCache::new();
    let mut first = json!({
        "search_index": { "status": "building" },
        "semantic_index": { "status": "building", "stage": "embedding", "embedded_chunks": 1 },
        "tier2": { "status": "ready" },
    });
    cache.annotate_plane_timings("/tmp/root", &mut first);
    let search_since = first["search_index"]["since_ms"]
        .as_u64()
        .expect("search since");
    let semantic_progress = first["semantic_index"]["last_progress_at_ms"]
        .as_u64()
        .expect("semantic progress");

    let mut unchanged = json!({
        "search_index": { "status": "building" },
        "semantic_index": { "status": "building", "stage": "embedding", "embedded_chunks": 1 },
        "tier2": { "status": "ready" },
    });
    cache.annotate_plane_timings("/tmp/root", &mut unchanged);
    assert_eq!(
        unchanged["search_index"]["since_ms"].as_u64(),
        Some(search_since)
    );
    assert_eq!(
        unchanged["semantic_index"]["last_progress_at_ms"].as_u64(),
        Some(semantic_progress)
    );

    std::thread::sleep(Duration::from_millis(2));
    let mut progressed = json!({
        "search_index": { "status": "ready" },
        "semantic_index": { "status": "building", "stage": "embedding", "embedded_chunks": 2 },
        "tier2": { "status": "ready" },
    });
    cache.annotate_plane_timings("/tmp/root", &mut progressed);
    assert!(
        progressed["search_index"]["since_ms"]
            .as_u64()
            .expect("ready since")
            >= search_since
    );
    assert!(
        progressed["semantic_index"]["last_progress_at_ms"]
            .as_u64()
            .expect("new progress")
            > semantic_progress
    );
}

/// The meaning fill dates itself: its start and its last store reach
/// the reply as it recorded them, however long ago, and the times
/// health keeps for planes that do not date themselves never replace
/// them.
#[test]
fn a_plane_that_dates_itself_is_reported_as_it_says() {
    let cache = HealthRollupCache::new();
    let mut first = json!({
        "semantic_index": {
            "status": "building", "stage": "filling", "files_pending": 9,
            "since_ms": 1_000, "last_progress_at_ms": 2_000,
        },
    });
    cache.annotate_plane_timings("/tmp/root", &mut first);
    assert_eq!(first["semantic_index"]["since_ms"], 1_000);
    assert_eq!(first["semantic_index"]["last_progress_at_ms"], 2_000);

    // Its counts change but it stored nothing: still 2_000, not the
    // time health saw the change.
    std::thread::sleep(Duration::from_millis(2));
    let mut moved = json!({
        "semantic_index": {
            "status": "building", "stage": "filling", "files_pending": 8,
            "since_ms": 1_000, "last_progress_at_ms": 2_000,
        },
    });
    cache.annotate_plane_timings("/tmp/root", &mut moved);
    assert_eq!(moved["semantic_index"]["last_progress_at_ms"], 2_000);

    // Before its first round it does not date itself yet: health's own
    // times stand in.
    let mut undated = json!({
        "semantic_index": { "status": "building", "stage": "filling" },
    });
    cache.annotate_plane_timings("/tmp/other", &mut undated);
    assert!(undated["semantic_index"]["since_ms"].as_u64().unwrap() > 2_000);
    assert!(
        undated["semantic_index"]["last_progress_at_ms"]
            .as_u64()
            .unwrap()
            > 2_000
    );
}

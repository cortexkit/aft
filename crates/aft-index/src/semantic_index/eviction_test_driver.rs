use super::*;

#[cfg(feature = "test-support")]
#[doc(hidden)]
pub fn root_eviction_retires_query_embed_health_and_backend_probes<F: FnOnce() -> bool>(
    make_evict: impl FnOnce(&Path) -> F,
) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let evict = make_evict(&root);
    record_query_embed_observation(Some(&root), 73, true);
    root_backend_probes().lock().unwrap().insert(
        root.clone(),
        RootBackendProbe {
            base_url: "http://localhost".to_string(),
            started: Instant::now(),
            in_flight: false,
            finished: Some((Instant::now(), Ok(()))),
        },
    );
    assert_eq!(query_embed_health_snapshot(&root).query_embed_timeouts, 1);

    assert!(evict());
    assert_eq!(
        query_embed_health_snapshot(&root),
        QueryEmbedHealthSnapshot::default()
    );
    assert!(!root_backend_probes().lock().unwrap().contains_key(&root));
}

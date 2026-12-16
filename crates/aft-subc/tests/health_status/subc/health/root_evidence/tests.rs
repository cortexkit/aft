use super::super::*;
use aft_tools::data_layer::checkout::RefreshCounts;

#[test]
fn refresh_fallback_counters_survive_compaction_without_marking_a_root_failed() {
    let counts = json!(RefreshCounts::new_for_test(3, 1, 0));
    let mut root = json!({"callgraph_refresh": counts});
    assert!(!health_failure_evidence(&root));
    compact_health_root(&mut root);
    reduce_health_root_details(&mut root);
    assert_eq!(root["callgraph_refresh"], counts);
}

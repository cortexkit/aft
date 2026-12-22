use super::*;
use crate::memory::MemoryEstimate;

pub(super) fn process_owners() -> Value {
    let mut owners = json!({
        "complete": false,
        "not_estimated": ["allocator_bookkeeping_and_uninstrumented_owners"],
        "skipped": [],
    });
    let [applicability_metrics, applicability_snapshots] =
        aft_engine::lsp::applicability_owner_memory();
    let [shell_records, artifact_owners, task_reads] =
        crate::bash_background::registry_owner_memory();
    let [checkouts, engines, generations, detached] =
        aft_index::data_layer::owner_memory::retained_memory();
    for (name, sample) in [
        (
            "root_commit_cache",
            aft_db::root_identity::key::root_commit_cache_memory(),
        ),
        (
            "artifact_cache_key_memo",
            aft_db::root_identity::key::artifact_key_memo_memory(),
        ),
        (
            "bound_checkout_roots",
            aft_index::data_layer::bound_checkouts::roots_memory(),
        ),
        (
            "project_content_storage_roots",
            aft_base::project_content::storage_roots_memory(),
        ),
        ("applicability_root_metrics", applicability_metrics),
        ("applicability_completed_snapshots", applicability_snapshots),
        ("shell_task_records", shell_records),
        ("shell_persisted_artifact_owners", artifact_owners),
        ("shell_task_read_records", task_reads),
        (
            "search_exact_text",
            aft_index::search_index::exact_lane::prepared_exact_text_memory(),
        ),
        (
            "search_matching_lines",
            crate::commands::semantic_search::matching_source_cache::owner_memory(),
        ),
        (
            "runner_status_sessions",
            aft_base::runner_status_state::retained_memory(),
        ),
        ("live_checkouts", checkouts),
        ("live_checkout_engines", engines),
        ("live_generations", generations),
        ("detached_drop_queue", detached),
    ] {
        insert_memory_owner(&mut owners, name, sample);
    }
    owners
}

/// Add an estimate and surface its omissions without serializing owner keys.
pub fn insert_memory_owner(owners: &mut Value, name: &'static str, sample: MemoryEstimate) {
    if sample.status == "busy"
        || ["instances_skipped", "locked_task_states"]
            .iter()
            .any(|key| sample.counts.get(*key).is_some_and(|count| *count > 0))
    {
        owners["skipped"]
            .as_array_mut()
            .expect("census skipped list")
            .push(json!(name));
    }
    let missing = owners["not_estimated"]
        .as_array_mut()
        .expect("census omission list");
    if sample.estimated_bytes.is_none() {
        missing.push(json!(name));
    }
    missing.extend(
        sample
            .not_estimated
            .iter()
            .map(|gap| json!(format!("{name}.{gap}"))),
    );
    owners[name] = json!(sample);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_census_reports_locks_as_skipped_not_zero() {
        let mut owners = json!({"complete": false, "not_estimated": [], "skipped": []});
        insert_memory_owner(&mut owners, "contended", MemoryEstimate::busy());
        assert_eq!(owners["skipped"], json!(["contended"]));
        assert_eq!(owners["not_estimated"], json!(["contended"]));
        assert!(owners["contended"]["estimated_bytes"].is_null());
    }
}

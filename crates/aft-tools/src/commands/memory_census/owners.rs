use super::*;
use crate::memory::MemoryEstimate;

/// Owners whose bytes are already in a root's planes: the checkout totals are
/// the sums of the same walks, and the engines and publications are parts of
/// them. Adding one to the attributed total would count it twice. What waits
/// in the detached drop queue has already left its root's row, so it is not
/// one of these.
const COUNTED_ON_ROOTS: [&str; 3] = [
    "live_checkouts",
    "live_checkout_engines",
    "live_generations",
];

/// Every process-wide owner's estimate, and the bytes of those no root's
/// planes count.
pub(super) fn process_owners() -> (Value, u64) {
    let mut attributed = 0u64;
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
            "runner_status_sessions",
            aft_base::runner_status_state::retained_memory(),
        ),
        ("live_checkouts", checkouts),
        ("live_checkout_engines", engines),
        ("live_generations", generations),
        ("detached_drop_queue", detached),
    ] {
        if !COUNTED_ON_ROOTS.contains(&name) {
            attributed = attributed.saturating_add(sample.estimated_bytes.unwrap_or(0));
        }
        insert_memory_owner(&mut owners, name, sample);
    }
    (owners, attributed)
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
    fn owners_outside_the_root_planes_join_the_attributed_total() {
        let (owners, attributed) = process_owners();
        let listed = |counted: bool| {
            owners
                .as_object()
                .unwrap()
                .iter()
                .filter(|(name, sample)| {
                    sample.is_object() && COUNTED_ON_ROOTS.contains(&name.as_str()) == counted
                })
                .map(|(_, sample)| sample["estimated_bytes"].as_u64().unwrap_or(0))
                .sum::<u64>()
        };
        assert_eq!(attributed, listed(false));
        for name in COUNTED_ON_ROOTS {
            assert!(owners[name].is_object(), "no owner is named {name}");
        }
        for name in [
            "applicability_completed_snapshots",
            "shell_task_records",
            "detached_drop_queue",
        ] {
            assert!(!COUNTED_ON_ROOTS.contains(&name));
            assert!(owners[name].is_object(), "no owner is named {name}");
        }
    }

    #[test]
    fn owner_census_reports_locks_as_skipped_not_zero() {
        let mut owners = json!({"complete": false, "not_estimated": [], "skipped": []});
        insert_memory_owner(&mut owners, "contended", MemoryEstimate::busy());
        assert_eq!(owners["skipped"], json!(["contended"]));
        assert_eq!(owners["not_estimated"], json!(["contended"]));
        assert!(owners["contended"]["estimated_bytes"].is_null());
    }
}

use super::*;
use crate::memory::MemoryEstimate;

/// Owners whose bytes are already in a root's planes: the checkout totals are
/// the sums of the same walks, and the engines and publications are parts of
/// them. Adding one to the attributed total would count it twice. What waits
/// in the detached drop queue has already left its root's row, so it is not
/// one of these.
pub(crate) const COUNTED_ON_ROOTS: [&str; 3] = [
    "live_checkouts",
    "live_checkout_engines",
    "live_generations",
];

/// What an allocator adds to a block on average by rounding its size up to
/// the next one it hands out. Measured over AFT's own allocations with macOS's
/// sizes: 12 to 14 bytes with ten open checkouts or more.
const ROUNDING_PER_BLOCK: u64 = 12;

/// What rounding adds to the blocks in use, where the allocator says how many
/// there are. Every other figure counts what was asked for, so this is part
/// of no other owner.
fn allocator_rounding(blocks_in_use: u64) -> MemoryEstimate {
    MemoryEstimate::partial(blocks_in_use.saturating_mul(ROUNDING_PER_BLOCK))
        .count_u64("blocks_in_use", blocks_in_use)
        .gap("estimated_from_the_mean_of_a_measurement")
}

/// Every process-wide owner's estimate, and the bytes of those no root's
/// planes count.
pub(super) fn process_owners(blocks_in_use: Option<u64>) -> (Value, u64) {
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
        (
            "path_names",
            aft_index::data_layer::owner_memory::path_names_memory(),
        ),
        (
            "file_lists",
            aft_index::data_layer::owner_memory::file_lists_memory(),
        ),
        (
            "vector_indexes",
            aft_index::data_layer::owner_memory::vector_indexes_memory(),
        ),
        (
            "callgraph_files",
            "unpublished_overlay_contents",
            aft_index::data_layer::owner_memory::callgraph_files_memory(),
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
        (
            "inspect_file_metrics",
            crate::inspect::scanners::metrics::retained_memory(),
        ),
        ("live_checkouts", checkouts),
        ("live_checkout_engines", engines),
        ("live_generations", generations),
        (
            "unpublished_overlay_contents",
            aft_index::data_layer::owner_memory::unpublished_overlay_memory(),
        ),
        ("detached_drop_queue", detached),
    ]
    .into_iter()
    .chain(blocks_in_use.map(|blocks| ("allocator_rounding", allocator_rounding(blocks))))
    {
        if !COUNTED_ON_ROOTS.contains(&name) {
            attributed = attributed.saturating_add(sample.estimated_bytes.unwrap_or(0));
        }
        insert_memory_owner(&mut owners, name, sample);
    }
    (owners, attributed)
}

/// Lists an owner that no root's planes count in a rendered `census`, and adds
/// its bytes to the attributed totals.
pub fn attribute_owner(census: &mut Value, name: &'static str, sample: MemoryEstimate) {
    let bytes = sample.estimated_bytes.unwrap_or(0);
    let process = &mut census["process"];
    for total in ["owners_attributed_bytes", "total_attributed_bytes"] {
        process[total] = json!(process[total].as_u64().unwrap_or(0).saturating_add(bytes));
    }
    for residual in ["unattributed_bytes", "unattributed_in_use_bytes"] {
        // Null when the platform reports no figure to subtract from.
        if let Some(left) = process[residual].as_i64() {
            let bytes = i64::try_from(bytes).unwrap_or(i64::MAX);
            process[residual] = json!(left.saturating_sub(bytes));
        }
    }
    insert_memory_owner(&mut census["owners"], name, sample);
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
        let (owners, attributed) = process_owners(Some(1_000));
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
        assert_eq!(owners["allocator_rounding"]["estimated_bytes"], 12_000);
        let (without, _) = process_owners(None);
        assert!(without.get("allocator_rounding").is_none());
        for name in [
            "path_names",
            "vector_indexes",
            "callgraph_files",
            "inspect_file_metrics",
            "applicability_completed_snapshots",
            "shell_task_records",
            "detached_drop_queue",
        ] {
            assert!(!COUNTED_ON_ROOTS.contains(&name));
            assert!(owners[name].is_object(), "no owner is named {name}");
        }
    }

    #[test]
    fn an_owner_added_later_joins_every_total_once() {
        let mut census = json!({
            "process": {
                "owners_attributed_bytes": 10,
                "total_attributed_bytes": 100,
                "unattributed_bytes": 5,
                "unattributed_in_use_bytes": null,
            },
            "owners": {"not_estimated": [], "skipped": []},
        });
        attribute_owner(&mut census, "late", MemoryEstimate::estimated(7));
        attribute_owner(&mut census, "contended", MemoryEstimate::busy());
        assert_eq!(
            census["process"],
            json!({
                "owners_attributed_bytes": 17,
                "total_attributed_bytes": 107,
                "unattributed_bytes": -2,
                "unattributed_in_use_bytes": null,
            })
        );
        assert_eq!(census["owners"]["late"]["estimated_bytes"], 7);
        assert_eq!(census["owners"]["skipped"], json!(["contended"]));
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

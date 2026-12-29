//! Passive per-root memory census management operation.

use serde_json::{json, Map, Value};

use crate::context::AppContext;
use crate::protocol::{RawRequest, Response};

mod owners;
pub(crate) use owners::COUNTED_ON_ROOTS;
pub use owners::{attribute_owner, insert_memory_owner};

pub const MEMORY_CENSUS_OPERATION: &str = "memory.census";

pub fn evictable_in_ms(bound_routes: usize, idle_ttl_ms: u64, age_ms: u64) -> Option<u64> {
    (bound_routes == 0).then_some(idle_ttl_ms.saturating_sub(age_ms))
}

/// Render a complete, uncapped census with a fresh allocator observation.
pub fn handle_memory_census(req: &RawRequest, ctx: &AppContext) -> Response {
    let snapshot = ctx.memory_snapshot_uncapped();
    let mut census = render_memory_census(&snapshot, None);
    census["cache_dir"] = serde_json::json!(ctx.cache_dir());
    census["cache_unavailable_reason"] = serde_json::json!(ctx
        .cache_unavailable_reason()
        .map(|reason| crate::root_cache::unavailable_code(&reason)));
    census["storage_dir"] = serde_json::json!(ctx.storage_dir());
    Response::success(&req.id, census)
}

pub fn render_memory_census(
    snapshot: &crate::memory::MemorySnapshot,
    lifecycle: Option<&Value>,
) -> Value {
    let mut roots = Map::new();
    for (root, detail) in &snapshot.roots {
        let mut row = render_root_row(root, detail);
        if let Some(lifecycle_row) = lifecycle
            .and_then(|value| value.get(root))
            .and_then(Value::as_object)
        {
            if let Some(object) = row.as_object_mut() {
                for (key, value) in lifecycle_row {
                    object.insert(key.clone(), value.clone());
                }
            }
        }
        roots.insert(root.clone(), row);
    }
    render_memory_census_with_roots(snapshot, roots)
}

/// Render the memory census using already-rendered project root rows.
pub fn render_memory_census_with_roots(
    snapshot: &crate::memory::MemorySnapshot,
    roots: Map<String, Value>,
) -> Value {
    render_memory_census_with_relief(snapshot, roots, crate::memory::last_allocator_relief())
}

fn render_memory_census_with_relief(
    snapshot: &crate::memory::MemorySnapshot,
    roots: Map<String, Value>,
    relief: crate::memory::LastAllocatorRelief,
) -> Value {
    let process = &snapshot.process;
    let dead_code_snapshots = crate::inspect::InspectManager::dead_code_snapshot_census();
    // Only macOS's allocator says how many blocks are in use.
    #[cfg(target_os = "macos")]
    let blocks_in_use = process.allocator.blocks_in_use;
    #[cfg(not(target_os = "macos"))]
    let blocks_in_use = None;
    let (owners, owners_attributed_bytes) = owners::process_owners(blocks_in_use);
    // Process-wide owners have no root row, so the snapshot's total misses
    // them; they are named here, so they are not unattributed.
    let total_attributed_bytes = process
        .total_attributed_bytes
        .saturating_add(owners_attributed_bytes);
    let slack = process.allocator.retained_slack_bytes.unwrap_or(0);
    let ages = process.allocator_observation_age_ms;
    let [malloc_default_zone, jemalloc] = allocator_census_fields(Some(&process.allocator), ages);
    let unattributed_in_use_bytes = process
        .allocator
        .bytes_in_use
        .map(|in_use| crate::memory::signed_difference(in_use, total_attributed_bytes));
    let unattributed_bytes = process.unattributed_bytes.map(|bytes| {
        bytes.saturating_sub(i64::try_from(owners_attributed_bytes).unwrap_or(i64::MAX))
    });
    let process_io = crate::process_io::ProcessIoSnapshot::capture().to_value();
    let mut result = json!({
        "process": {
            "phys_footprint_bytes": process.phys_footprint_bytes,
            "rss_bytes": process.rss_bytes,
            "allocator_slack_bytes": slack,
            "allocator_slack_label": crate::memory::ALLOCATOR_SLACK_LABEL,
            "allocator_slack_measured": process.allocator_slack_measured,
            "allocator_observation_age_ms": ages,
            "malloc_default_zone": malloc_default_zone,
            "jemalloc": jemalloc,
            "sqlite_bytes": process.sqlite.memory_used_bytes,
            "reusable_parser_pools": process.reusable_parser_pools,
            // Shared semantic bases are attributed once for the whole process,
            // not on any root row; show them so the total adds up.
            "shared_semantic_base_bytes": snapshot.shared_semantic_bases.estimated_bytes.unwrap_or(0),
            "owners_attributed_bytes": owners_attributed_bytes,
            "total_attributed_bytes": total_attributed_bytes,
            "unattributed_bytes": unattributed_bytes,
            "unattributed_in_use_bytes": unattributed_in_use_bytes,
            "last_relief_at_ms": relief.at_ms,
            "last_relief_source": relief.source,
            // Two figures, not one "freed" number: what the allocator's own
            // accounting says it returned (source names what that measures on
            // this platform) and what the process was seen to give up.
            "last_relief_allocator_accounting_bytes": relief.accounting_bytes,
            "last_relief_allocator_accounting_source": relief.accounting_source,
            "last_relief_rss_drop_bytes": relief.rss_drop_bytes,
            "last_relief_phys_footprint_drop_bytes": relief.phys_footprint_drop_bytes,
            "last_relief_phys_footprint_before_bytes": relief.phys_footprint_before_bytes,
            "last_relief_phys_footprint_after_bytes": relief.phys_footprint_after_bytes,
            "dead_code_snapshots": {
                "roots": dead_code_snapshots.roots,
                "bytes": dead_code_snapshots.bytes,
                "drops": dead_code_snapshots.drops,
            },
            "process_io": process_io.clone(),
        },
        "owners": owners,
        "process_io": process_io,
    });
    // The data layer's block cache is shared by every checkout, so it is
    // attributed once here, never on a root row. Present only once a
    // checkout of this process has bound.
    if let Some(cache) = &snapshot.data_layer_block_cache {
        result["process"]["data_layer_block_cache_bytes"] =
            json!(process.data_layer_block_cache_bytes);
        result["process"]["data_layer_block_cache"] = json!(cache);
    }
    // The rows are already JSON. Move them into the reply rather than
    // serializing and allocating a second copy of every root's object.
    result["roots"] = Value::Object(roots);
    result
}

/// Both allocator rows are present even when no allocator sample is available.
pub fn allocator_census_fields(
    snapshot: Option<&crate::memory::AllocatorMemorySnapshot>,
    age_ms: Option<u64>,
) -> [Value; 2] {
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    let missing = || {
        let reason = snapshot
            .and_then(|sample| sample.not_estimated)
            .unwrap_or("allocator_observation_unavailable");
        json!({ "status": "unavailable", "reason": reason, "age_ms": age_ms })
    };
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    let _ = (snapshot, age_ms);
    let unsupported = |reason| json!({ "status": "unavailable", "reason": reason, "age_ms": null });

    #[cfg(target_os = "macos")]
    let malloc_default_zone = snapshot
        .and_then(|sample| {
            Some(json!({
                "status": "measured", "age_ms": age_ms,
                "blocks_in_use": sample.blocks_in_use?, "size_in_use": sample.bytes_in_use?,
                "size_allocated": sample.size_allocated?,
            }))
        })
        .unwrap_or_else(missing);
    #[cfg(not(target_os = "macos"))]
    let malloc_default_zone = unsupported("requires_macos_default_zone");

    #[cfg(target_os = "linux")]
    let jemalloc = snapshot
        .and_then(|sample| sample.jemalloc.as_ref())
        .map(|stats| {
            let mut stats = json!(stats);
            stats["status"] = json!("measured");
            stats["age_ms"] = json!(age_ms);
            stats
        })
        .unwrap_or_else(missing);
    #[cfg(not(target_os = "linux"))]
    let jemalloc = unsupported("requires_linux_jemalloc");
    [malloc_default_zone, jemalloc]
}

fn plane_count(plane: &crate::memory::MemoryEstimate, name: &str) -> u64 {
    plane.counts.get(name).copied().unwrap_or(0)
}

fn render_root_row(root: &str, detail: &crate::memory::RootMemorySnapshot) -> Value {
    #[cfg(test)]
    ROOT_ROW_RENDERS.with(|renders| renders.set(renders.get() + 1));
    let search = detail.trigram.estimated_bytes.unwrap_or(0);
    let semantic = detail.semantic.estimated_bytes.unwrap_or(0);
    let symbols = detail.symbols.estimated_bytes.unwrap_or(0);
    let callgraph = detail.callgraph.estimated_bytes.unwrap_or(0);
    let callgraph_projection = detail.callgraph_projection.estimated_bytes.unwrap_or(0);
    let inspect = detail.inspect.estimated_bytes.unwrap_or(0);
    let pending_install = detail.pending_install.estimated_bytes.unwrap_or(0);
    let attributed_bytes = [
        &detail.trigram,
        &detail.semantic,
        &detail.symbols,
        &detail.callgraph,
        &detail.callgraph_projection,
        &detail.inspect,
        &detail.pending_install,
        &detail.exact_memo,
        &detail.compression_filters,
        &detail.bash,
        &detail.lsp,
        &detail.parser_pool,
    ]
    .into_iter()
    .chain(detail.data_layer.as_ref())
    .filter_map(|estimate| estimate.estimated_bytes)
    .fold(detail.watch_runtime_bytes.unwrap_or(0), u64::saturating_add);
    let mut row = json!({
        "root": root,
        "root_id": root,
        "bound_routes": 0,
        "last_request_age_ms": 0,
        "idle_ttl_ms": 0,
        "lsp_idle_ttl_ms": 0,
        "evictable_in_ms": Value::Null,
        "planes": {
            "search": search,
            "semantic": semantic,
            "symbols": symbols,
            "callgraph": callgraph,
            "callgraph_projection": callgraph_projection,
            "inspect": inspect,
            "pending_install": pending_install,
            "exact_memo": detail.exact_memo.estimated_bytes.unwrap_or(0),
            "compression_filters": detail.compression_filters.estimated_bytes.unwrap_or(0),
            "bash": detail.bash.estimated_bytes.unwrap_or(0),
            "lsp": detail.lsp.estimated_bytes.unwrap_or(0),
            "parser_pool": detail.parser_pool.estimated_bytes.unwrap_or(0),
        },
        "attributed_bytes": attributed_bytes,
        "watch_runtime_bytes": detail.watch_runtime_bytes,
        "exact_memo": detail.exact_memo,
        "compression_filters": detail.compression_filters,
        "lsp": detail.lsp,
        "inspect": detail.inspect,
        // Included in the semantic plane, not an additional plane to sum.
        "semantic_worker_bytes": detail.semantic.counts.get("worker_index_bytes").copied().unwrap_or(0),
        "semantic_overlay_bytes": detail.semantic.counts.get("checkout_overlay_bytes").copied().unwrap_or(0),
        // Likewise parts of the callgraph and symbols planes: which files each
        // recent read policy admits, and the symbol cache's own hash table.
        "callgraph_admission_bytes": plane_count(&detail.callgraph, "admission_bytes"),
        "symbol_table_bytes": plane_count(&detail.symbols, "table_bytes"),
        "evictable_bytes": detail.evictable_bytes(),
        "lsp_children": { "count": 0, "rss_bytes": 0 },
    });
    // Present only while the data layer runs. The bytes each of its planes
    // holds alone are already in `search`, `callgraph` and `semantic`; this
    // plane is what they share (the checkout state lists, open segments and
    // snapshot). The object itemises every figure and names any part a
    // contended lock kept out, so a partial figure never reads as complete.
    if let Some(data_layer) = &detail.data_layer {
        row["planes"]["data_layer"] = json!(data_layer.estimated_bytes.unwrap_or(0));
        row["data_layer"] = json!(data_layer);
    }
    row
}

/// Cache only snapshot-derived rows. Process counters and lifecycle overlays
/// remain live, and the health publisher adds the current index-walk ages.
#[derive(Default)]
/// Cache rendered root rows across memory-census snapshots.
pub struct CensusRootRows {
    rows: std::collections::BTreeMap<String, (RootRowInputs, Value)>,
}

#[derive(PartialEq, Eq)]
struct RootRowInputs {
    planes: [u64; 12],
    watch_runtime_bytes: Option<u64>,
    exact_memo: crate::memory::MemoryEstimate,
    compression_filters: crate::memory::MemoryEstimate,
    lsp: crate::memory::MemoryEstimate,
    inspect: crate::memory::MemoryEstimate,
    semantic_worker: u64,
    semantic_overlay: u64,
    callgraph_admission: u64,
    symbol_table: u64,
    evictable: u64,
    /// Rendered whole as the row's `data_layer` object.
    data_layer: Option<crate::memory::MemoryEstimate>,
}

impl From<&crate::memory::RootMemorySnapshot> for RootRowInputs {
    fn from(detail: &crate::memory::RootMemorySnapshot) -> Self {
        Self {
            planes: [
                &detail.trigram,
                &detail.semantic,
                &detail.symbols,
                &detail.callgraph,
                &detail.callgraph_projection,
                &detail.inspect,
                &detail.pending_install,
                &detail.exact_memo,
                &detail.compression_filters,
                &detail.bash,
                &detail.lsp,
                &detail.parser_pool,
            ]
            .map(|plane| plane.estimated_bytes.unwrap_or(0)),
            watch_runtime_bytes: detail.watch_runtime_bytes,
            exact_memo: detail.exact_memo.clone(),
            compression_filters: detail.compression_filters.clone(),
            lsp: detail.lsp.clone(),
            inspect: detail.inspect.clone(),
            semantic_worker: detail
                .semantic
                .counts
                .get("worker_index_bytes")
                .copied()
                .unwrap_or(0),
            semantic_overlay: detail
                .semantic
                .counts
                .get("checkout_overlay_bytes")
                .copied()
                .unwrap_or(0),
            callgraph_admission: plane_count(&detail.callgraph, "admission_bytes"),
            symbol_table: plane_count(&detail.symbols, "table_bytes"),
            evictable: detail.evictable_bytes(),
            data_layer: detail.data_layer.clone(),
        }
    }
}

impl CensusRootRows {
    /// Render root rows and reuse cached rows whose displayed inputs did not change.
    pub fn render(&mut self, snapshot: &crate::memory::MemorySnapshot) -> Map<String, Value> {
        self.rows
            .retain(|root, _| snapshot.roots.contains_key(root));
        snapshot
            .roots
            .iter()
            .map(|(root, detail)| {
                let inputs = RootRowInputs::from(detail);
                let entry = self.rows.entry(root.clone()).or_insert_with(|| {
                    (RootRowInputs::from(detail), render_root_row(root, detail))
                });
                // Only rendered inputs invalidate a row. Index diagnostics and
                // counts not shown in the census can change on every read.
                if entry.0 != inputs {
                    *entry = (inputs, render_root_row(root, detail));
                }
                (root.clone(), entry.1.clone())
            })
            .collect()
    }
}

#[cfg(test)]
thread_local! {
    static ROOT_ROW_RENDERS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{MemoryEstimate, MemorySnapshot, RootMemorySnapshot};
    use serde_json::json;
    use std::collections::BTreeMap;

    fn row_cache_fixture() -> MemorySnapshot {
        let zero = MemoryEstimate::estimated(0);
        let root = RootMemorySnapshot::new(
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero,
        );
        crate::memory_census::snapshot("ready", BTreeMap::from([("/repo".to_string(), root)]))
    }

    #[test]
    fn memory_census_labels_attributed_and_overlapping_owner_bytes() {
        let mut data = render_memory_census(&row_cache_fixture(), None);
        let before = data["process"]["total_attributed_bytes"].as_u64().unwrap();
        let size = 64 * 1024 * 1024;
        attribute_owner(&mut data, "sample", MemoryEstimate::estimated(size));
        let after = data["process"]["total_attributed_bytes"].as_u64().unwrap();
        assert_eq!(after - before, size);

        let human = crate::cli::profile::render_memory_census_human(&data);
        let included = data["process"]["owners_attributed_bytes"].as_u64().unwrap();
        assert!(human.contains(&format!(
            "Owner estimates (partial; {included} bytes already included in total attributed):"
        )));
        assert!(human.contains("  sample: estimated_bytes=67108864"));
        for owner in [
            "live_checkouts",
            "live_checkout_engines",
            "live_generations",
        ] {
            assert!(human.contains(&format!("  {owner}: (overlaps root rows)")));
        }
    }

    #[test]
    fn memory_census_renders_signed_process_and_in_use_residuals() {
        let mut snapshot = row_cache_fixture();
        snapshot.process.phys_footprint_bytes = None;
        snapshot.process.rss_bytes = Some(120);
        snapshot.process.allocator.retained_slack_bytes = Some(1_000);
        snapshot.process.allocator.bytes_in_use = Some(100);
        for (attributed, residual) in [(70, 50), (130, -10)] {
            snapshot.process.total_attributed_bytes = attributed;
            snapshot.process.unattributed_bytes = Some(residual);
            let rendered = render_memory_census(&snapshot, None);
            assert_eq!(rendered["process"]["allocator_slack_bytes"], 1_000);
            // Other tests of this process can register shell or applicability
            // owners, which the total also counts.
            let owners = rendered["process"]["owners_attributed_bytes"]
                .as_i64()
                .unwrap();
            assert_eq!(
                rendered["process"]["total_attributed_bytes"],
                i64::try_from(attributed).unwrap() + owners
            );
            assert_eq!(rendered["process"]["unattributed_bytes"], residual - owners);
            assert_eq!(
                rendered["process"]["unattributed_in_use_bytes"],
                residual - 20 - owners
            );
        }
        snapshot.process.allocator.bytes_in_use = None;
        assert!(
            render_memory_census(&snapshot, None)["process"]["unattributed_in_use_bytes"].is_null()
        );
    }

    #[test]
    fn memory_census_renders_checkout_relief_alongside_owner_and_allocator_samples() {
        let snapshot = row_cache_fixture();
        for source in ["refresh_fallback", "checkout_teardown"] {
            let relief = crate::memory::LastAllocatorRelief {
                at_ms: Some(50),
                source: Some(source),
                accounting_bytes: 4096,
                accounting_source: Some(crate::memory::RELIEF_ACCOUNTING_SOURCE_JEMALLOC),
                rss_drop_bytes: Some(0),
                phys_footprint_drop_bytes: Some(2048),
                phys_footprint_before_bytes: Some(8192),
                phys_footprint_after_bytes: Some(6144),
            };
            let census = render_memory_census_with_relief(&snapshot, Map::new(), relief);
            let process = &census["process"];
            assert_eq!(process["last_relief_source"], source);
            assert_eq!(process["last_relief_at_ms"], 50);
            assert_eq!(process["last_relief_phys_footprint_before_bytes"], 8192);
            assert_eq!(process["last_relief_phys_footprint_after_bytes"], 6144);
            assert_eq!(process["last_relief_phys_footprint_drop_bytes"], 2048);
            assert!(process.get("unattributed_in_use_bytes").is_some());
            assert!(process["malloc_default_zone"]["status"].is_string());
            assert!(process["jemalloc"]["status"].is_string());
            assert_eq!(census["owners"]["complete"], false);
        }
    }

    #[test]
    fn census_render_moves_110_prebuilt_rows_without_copying() {
        let snapshot = row_cache_fixture();
        let roots = (0..110)
            .map(|index| {
                let root = format!("/repo-{index}");
                (
                    root.clone(),
                    render_root_row(&root, &snapshot.roots["/repo"]),
                )
            })
            .collect::<Map<_, _>>();
        // Moving JSON preserves its string buffers; serializing it allocates
        // new buffers while the input is still alive.
        let buffers = roots
            .iter()
            .map(|(root, row)| {
                (
                    root.clone(),
                    row["root"].as_str().unwrap().as_ptr() as usize,
                )
            })
            .collect::<BTreeMap<_, _>>();
        let rendered = render_memory_census_with_roots(&snapshot, roots);
        let copies = buffers
            .iter()
            .filter(|(root, buffer)| {
                rendered["roots"][root.as_str()]["root"]
                    .as_str()
                    .unwrap()
                    .as_ptr() as usize
                    != **buffer
            })
            .count();
        println!("prebuilt census rows copied: {copies}/110");
        assert_eq!(
            copies, 0,
            "prebuilt JSON rows were serialized into another copy"
        );
    }

    #[test]
    fn census_110_roots_ignore_unrendered_churn_but_keep_current_numbers() {
        let mut snapshot = row_cache_fixture();
        let detail = snapshot.roots.remove("/repo").unwrap();
        for root in 0..110 {
            snapshot
                .roots
                .insert(format!("/repo-{root}"), detail.clone());
        }
        let mut cache = CensusRootRows::default();
        let first = cache.render(&snapshot);
        for detail in snapshot.roots.values_mut() {
            detail.trigram.counts.insert("files".into(), 1001);
            detail.semantic.counts.insert("chunks".into(), 2001);
        }
        let before = ROOT_ROW_RENDERS.with(|renders| renders.get());
        let second = cache.render(&snapshot);
        let rendered = ROOT_ROW_RENDERS.with(|renders| renders.get()) - before;
        println!("110-root metadata-only churn: {rendered} root row renders/tick");
        assert_eq!(
            rendered, 0,
            "unrendered diagnostics invalidated census rows"
        );
        assert_eq!(first, second);

        let detail = snapshot.roots.get_mut("/repo-0").unwrap();
        detail.trigram.estimated_bytes = Some(42);
        detail
            .semantic
            .counts
            .insert("worker_index_bytes".into(), 7);
        detail
            .semantic
            .counts
            .insert("checkout_overlay_bytes".into(), 9);
        let updated = cache.render(&snapshot);
        assert_eq!(ROOT_ROW_RENDERS.with(|renders| renders.get()) - before, 1);
        assert_eq!(updated["/repo-0"]["planes"]["search"], 42);
        assert_eq!(updated["/repo-0"]["semantic_worker_bytes"], 7);
        assert_eq!(updated["/repo-0"]["semantic_overlay_bytes"], 9);
        assert_eq!(updated["/repo-0"]["attributed_bytes"], 42);
    }

    #[test]
    fn census_rows_name_the_admission_state_and_the_symbol_table() {
        let mut snapshot = row_cache_fixture();
        let mut cache = CensusRootRows::default();
        let empty = cache.render(&snapshot);
        assert_eq!(empty["/repo"]["callgraph_admission_bytes"], 0);
        assert_eq!(empty["/repo"]["symbol_table_bytes"], 0);
        let detail = snapshot.roots.get_mut("/repo").unwrap();
        detail.callgraph.counts.insert("admission_bytes".into(), 7);
        detail.symbols.counts.insert("table_bytes".into(), 9);
        let named = cache.render(&snapshot);
        assert_eq!(named["/repo"]["callgraph_admission_bytes"], 7);
        assert_eq!(named["/repo"]["symbol_table_bytes"], 9);
    }

    #[test]
    fn census_row_key_covers_every_rendered_input() {
        let mut snapshot = row_cache_fixture();
        let mut cache = CensusRootRows::default();
        cache.render(&snapshot);
        for plane in 0..12 {
            let detail = snapshot.roots.get_mut("/repo").unwrap();
            let changed = match plane {
                0 => &mut detail.trigram,
                1 => &mut detail.semantic,
                2 => &mut detail.symbols,
                3 => &mut detail.callgraph,
                4 => &mut detail.callgraph_projection,
                5 => &mut detail.inspect,
                6 => &mut detail.pending_install,
                7 => &mut detail.exact_memo,
                8 => &mut detail.compression_filters,
                9 => &mut detail.bash,
                10 => &mut detail.lsp,
                _ => &mut detail.parser_pool,
            };
            changed.estimated_bytes = Some(100 + plane);
            let actual = cache.render(&snapshot);
            assert_eq!(
                actual["/repo"],
                render_root_row("/repo", &snapshot.roots["/repo"])
            );
        }
    }

    #[test]
    fn memory_census_attributes_watcher_slots_and_refreshes_cached_rows() {
        let mut snapshot = row_cache_fixture();
        let mut rows = CensusRootRows::default();
        let first = rows.render(&snapshot);
        assert_eq!(first["/repo"]["watch_runtime_bytes"], 0);
        assert_eq!(first["/repo"]["attributed_bytes"], 0);

        let row = snapshot
            .roots
            .remove("/repo")
            .unwrap()
            .with_watch_runtime_bytes(Some(1024));
        assert_eq!(row.rollup().attributed_bytes, 1024);
        snapshot.roots.insert("/repo".into(), row);
        let updated = rows.render(&snapshot);
        assert_eq!(updated["/repo"]["watch_runtime_bytes"], 1024);
        assert_eq!(updated["/repo"]["attributed_bytes"], 1024);
    }

    #[test]
    fn census_attributes_query_cache_bytes_and_invalidates_owner_counts() {
        let mut snapshot = row_cache_fixture();
        let detail = snapshot.roots.remove("/repo").unwrap().with_query_caches(
            crate::memory::MemoryEstimate::estimated(500).count("candidates", 3),
            crate::memory::MemoryEstimate::estimated(100).count("filters", 19),
        );
        snapshot.roots.insert("/repo".into(), detail);
        let mut cache = CensusRootRows::default();
        let first = cache.render(&snapshot);
        assert_eq!(first["/repo"]["planes"]["exact_memo"], 500);
        assert_eq!(first["/repo"]["planes"]["compression_filters"], 100);
        assert_eq!(first["/repo"]["attributed_bytes"], 600);
        assert_eq!(first["/repo"]["exact_memo"]["candidates"], 3);
        snapshot
            .roots
            .get_mut("/repo")
            .unwrap()
            .exact_memo
            .counts
            .insert("candidates".into(), 4);
        let second = cache.render(&snapshot);
        assert_eq!(second["/repo"]["exact_memo"]["candidates"], 4);
        assert_eq!(second["/repo"]["attributed_bytes"], 600);
    }

    #[test]
    fn memory_census_renders_lsp_and_inspect_details_even_when_subtotals_do_not_change() {
        use crate::memory::MemoryEstimate;
        let mut snapshot = row_cache_fixture();
        let mut cache = CensusRootRows::default();
        let root = snapshot.roots.get_mut("/repo").unwrap();
        root.lsp = MemoryEstimate::partial(500).count("event_channel_items", 3);
        root.inspect = MemoryEstimate::partial(800).count_u64("oxc_fact_payload_bytes", 200);
        let first = cache.render(&snapshot);
        assert_eq!(first["/repo"]["planes"]["lsp"], 500);
        assert_eq!(first["/repo"]["planes"]["inspect"], 800);
        assert_eq!(first["/repo"]["lsp"]["event_channel_items"], 3);
        assert_eq!(first["/repo"]["inspect"]["oxc_fact_payload_bytes"], 200);
        let root = snapshot.roots.get_mut("/repo").unwrap();
        root.lsp.counts.insert("event_channel_items".into(), 4);
        root.inspect
            .counts
            .insert("oxc_fact_payload_bytes".into(), 300);
        let second = cache.render(&snapshot);
        assert_eq!(second["/repo"]["lsp"]["event_channel_items"], 4);
        assert_eq!(second["/repo"]["inspect"]["oxc_fact_payload_bytes"], 300);
        assert_eq!(
            second["/repo"]["attributed_bytes"],
            first["/repo"]["attributed_bytes"]
        );

        let census = render_memory_census(&snapshot, None);
        let relief_source = census["process"].get("last_relief_source").unwrap();
        assert!(relief_source.is_null() || relief_source.is_string());
        for field in [
            "last_relief_phys_footprint_before_bytes",
            "last_relief_phys_footprint_after_bytes",
        ] {
            let reading = census["process"].get(field).unwrap();
            assert!(reading.is_null() || reading.is_u64());
        }
        assert_eq!(
            census["process"]["reusable_parser_pools"]["bytes_status"],
            "partial"
        );
        assert!(census["process"]["reusable_parser_pools"]["parsers"].is_u64());
        assert!(census["process"]["reusable_parser_pools"]["threads_with_parsers"].is_u64());
    }

    #[test]
    fn census_row_cache_follows_the_data_layer() {
        let mut snapshot = row_cache_fixture();
        let mut cache = CensusRootRows::default();
        cache.render(&snapshot);
        let detail = snapshot
            .roots
            .remove("/repo")
            .unwrap()
            .with_data_layer(Some(
                MemoryEstimate::estimated(64).count("bound_checkouts", 1),
            ));
        snapshot.roots.insert("/repo".into(), detail);
        let bound = cache.render(&snapshot);
        assert_eq!(bound["/repo"]["planes"]["data_layer"], 64);
        assert_eq!(bound["/repo"]["attributed_bytes"], 64);
        assert_eq!(bound["/repo"]["evictable_bytes"], 64);
        // A change to the data layer's counts alone is rendered too.
        snapshot
            .roots
            .get_mut("/repo")
            .unwrap()
            .data_layer
            .as_mut()
            .unwrap()
            .counts
            .insert("bound_checkouts".into(), 0);
        assert_eq!(
            cache.render(&snapshot)["/repo"]["data_layer"]["bound_checkouts"],
            0
        );
    }

    #[test]
    fn census_row_cache_reuses_unchanged_rows() {
        let snapshot = row_cache_fixture();
        let mut cache = CensusRootRows::default();
        let before = ROOT_ROW_RENDERS.with(|renders| renders.get());
        let first = cache.render(&snapshot);
        let second = cache.render(&snapshot);
        assert_eq!(ROOT_ROW_RENDERS.with(|renders| renders.get()) - before, 1);
        assert_eq!(first, second);
    }

    #[test]
    fn census_row_cache_invalidates_changed_inputs() {
        let mut snapshot = row_cache_fixture();
        let mut cache = CensusRootRows::default();
        cache.render(&snapshot);
        snapshot.roots.get_mut("/repo").unwrap().trigram = MemoryEstimate::estimated(42);
        let before = ROOT_ROW_RENDERS.with(|renders| renders.get());
        let updated = cache.render(&snapshot);
        assert_eq!(ROOT_ROW_RENDERS.with(|renders| renders.get()) - before, 1);
        assert_eq!(updated["/repo"]["planes"]["search"], 42);
        assert_eq!(updated["/repo"]["attributed_bytes"], 42);
    }

    #[test]
    fn census_row_cache_prunes_departed_roots() {
        let mut snapshot = row_cache_fixture();
        let mut cache = CensusRootRows::default();
        cache.render(&snapshot);
        snapshot.roots.clear();
        assert!(cache.render(&snapshot).is_empty());
        assert!(cache.rows.is_empty());
    }

    #[test]
    fn memory_census_names_unavailable_allocator_samples() {
        for sample in allocator_census_fields(None, None) {
            assert_eq!(sample["status"], "unavailable");
            assert!(!sample["reason"].as_str().unwrap().is_empty());
            assert!(sample["age_ms"].is_null());
        }
    }

    #[test]
    fn rendering_a_published_census_does_not_walk_allocator_statistics() {
        let zero = MemoryEstimate::estimated(0);
        let root = RootMemorySnapshot::new(
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero,
        );
        let mut roots = BTreeMap::new();
        roots.insert("/repo".to_string(), root);
        let snapshot = crate::memory_census::snapshot("ready", roots);
        let before = crate::memory::allocator_snapshot_calls_for_test();
        let _ = render_memory_census(&snapshot, None);
        assert_eq!(crate::memory::allocator_snapshot_calls_for_test(), before);
    }

    #[test]
    fn memory_census_measures_allocator_once_per_call() {
        let _allocator_test_lock = crate::memory::allocator_observation_test_lock();
        crate::memory::reset_allocator_observation_for_test();
        let ctx = crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        );
        let request = RawRequest {
            id: "memory-census".to_string(),
            command: MEMORY_CENSUS_OPERATION.to_string(),
            lsp_hints: None,
            session_id: None,
            params: json!({}),
        };
        let before = crate::memory::allocator_snapshot_calls_for_test();
        let response = handle_memory_census(&request, &ctx);

        assert!(response.data.is_object());
        #[cfg(target_os = "linux")]
        {
            let stats = &response.data["process"]["jemalloc"];
            assert_eq!(stats["accounting_source"], "jemalloc");
            assert!(stats["age_ms"].is_u64());
            let allocated = stats["allocated"].as_u64().unwrap();
            let active = stats["active"].as_u64().unwrap();
            let resident = stats["resident"].as_u64().unwrap();
            assert!(allocated > 0 && allocated <= active && active <= resident);
            assert!(stats["retained"].is_u64());
        }
        #[cfg(target_os = "macos")]
        {
            let stats = &response.data["process"]["malloc_default_zone"];
            if stats["status"] == "measured" {
                assert!(stats["age_ms"].is_u64());
                assert!(stats["blocks_in_use"].as_u64().unwrap() > 0);
                assert!(
                    stats["size_in_use"].as_u64().unwrap()
                        <= stats["size_allocated"].as_u64().unwrap()
                );
            } else {
                assert_eq!(stats["status"], "unavailable");
                assert_eq!(stats["reason"], "malloc_default_zone_unavailable");
            }
        }
        assert_eq!(
            crate::memory::allocator_snapshot_calls_for_test(),
            before + 1
        );
    }

    #[test]
    fn bound_roots_have_no_eviction_horizon() {
        assert_eq!(evictable_in_ms(1, 1_000, 100), None);
        assert_eq!(evictable_in_ms(0, 1_000, 100), Some(900));
    }

    #[test]
    fn census_reports_projection_plane_and_fleet_line() {
        let zero = MemoryEstimate::estimated(0);
        let root = RootMemorySnapshot::new(
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            MemoryEstimate::estimated(41),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero,
        );
        let mut roots = BTreeMap::new();
        roots.insert("/repo".to_string(), root);
        let value = render_memory_census(&crate::memory_census::snapshot("ready", roots), None);
        assert_eq!(
            value["roots"]["/repo"]["planes"]["callgraph_projection"],
            json!(41)
        );
        assert_eq!(value["roots"]["/repo"]["attributed_bytes"], json!(41));
        assert!(value["process"]["dead_code_snapshots"]["roots"].is_number());
        assert!(value["process"]["dead_code_snapshots"]["bytes"].is_number());
        assert!(value["process"]["dead_code_snapshots"]["drops"].is_number());
    }

    #[test]
    fn census_reports_search_and_symbols_with_byte_exact_sum() {
        let zero = MemoryEstimate::estimated(0);
        let root = RootMemorySnapshot::new(
            zero.clone(),
            MemoryEstimate::estimated(17),
            MemoryEstimate::estimated(29),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero.clone(),
            zero,
        );
        let mut roots = BTreeMap::new();
        roots.insert("/repo".to_string(), root);
        let value = render_memory_census(&crate::memory_census::snapshot("ready", roots), None);
        let row = &value["roots"]["/repo"];
        assert_eq!(row["planes"]["search"], json!(17));
        assert_eq!(row["planes"]["symbols"], json!(29));
        assert_eq!(row["attributed_bytes"], json!(46));
    }

    #[test]
    fn census_carries_process_io_object_and_updated_slack_label() {
        let snapshot = crate::memory_census::snapshot("ready", BTreeMap::new());
        let value = render_memory_census(&snapshot, None);
        assert_eq!(
            value["process"]["allocator_slack_label"],
            crate::memory::ALLOCATOR_SLACK_LABEL
        );
        assert!(value["process"].get("last_relief_freed_bytes").is_none());
        assert!(value["process"]["last_relief_allocator_accounting_bytes"].is_u64());
        assert!(value["process"].get("last_relief_rss_drop_bytes").is_some());
        for io in [&value["process_io"], &value["process"]["process_io"]] {
            assert!(io["available"].is_boolean());
            assert!(io["sampled_at_ms"].is_u64());
            if io["available"].as_bool() == Some(true) {
                assert!(io["diskio_bytes_read"].is_u64());
                assert!(io["diskio_bytes_written"].is_u64());
                assert!(io["logical_bytes_written"].is_u64());
            } else {
                assert!(io.get("diskio_bytes_read").is_none());
                assert!(io.get("diskio_bytes_written").is_none());
                assert!(io.get("logical_bytes_written").is_none());
            }
        }
    }
}

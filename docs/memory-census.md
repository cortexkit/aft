# AFT memory census contract

`memory.census` is a passive management operation. It is not an agent tool and
is not a channel-0 control operation. A subc client discovers it in AFT's
`management_surface` provider role, opens a route to
`RouteTarget::ManagementSurface { module_id: "aft" }`, and sends this body on
the bound route channel:

```json
{"op":"memory.census"}
```

The bind requires a first-party principal (`Direct` or a reserved CortexKit
module id), acknowledges in one round trip, and creates no project actor,
configure request, watcher, session registration, or background subscription.
Untrusted binds receive `route_refused`. The immediate bind acknowledgment
matches insula's management server (`crates/quota-module/src/main.rs:555-594`),
and route replies echo the request channel, epoch, and correlation as its
`usage.get` handler does (`main.rs:845-993`). The operation reads the health
worker's published snapshot; it does not enumerate processes or walk allocator
statistics. AFT's consumer-verified wire reply is:

```json
{"op":"memory.census","status":"ok","data":{"roots":{},"process":{},"owners":{"complete":false,"not_estimated":[]}}}
```

`subc-protocol` 0.10 defines the provider at
[`manifest.rs:55-59`](https://docs.rs/crate/subc-protocol/0.10.0/source/src/manifest.rs)
and each operation as `{name, kind}` at `manifest.rs:145-157`;
`memory.census` is a `query`. An undeclared operation or an agent-tool envelope
on this route is refused with `unknown_management_op`.

The `data` payload is:

```json
{
  "roots": {
    "/worktree": {
      "root": "/worktree",
      "root_id": "/worktree",
      "bound_routes": 0,
      "last_request_age_ms": 0,
      "idle_ttl_ms": 1800000,
      "lsp_idle_ttl_ms": 600000,
      "evictable_in_ms": 1800000,
      "planes": {"search": 0, "semantic": 0, "symbols": 0, "callgraph": 0, "callgraph_projection": 0, "inspect": 0, "pending_install": 0, "exact_memo": 0, "compression_filters": 0, "bash": 0, "lsp": 0, "parser_pool": 0},
      "exact_memo": {"status": "ready", "bytes_status": "partial", "estimated_bytes": 0, "entries": 0, "candidates": 0, "file_digests": 0, "descriptors": 0, "lifecycle_keys": 0, "literal_presence_entries": 0, "payload_budget_bytes": 8388608, "not_estimated": ["in_flight_verifiers_and_detached_readers"]},
      "compression_filters": {"status": "ready", "bytes_status": "partial", "estimated_bytes": 0, "filters": 0, "command_keywords": 0, "not_estimated": ["compiled_regex_automata"]},
      "lsp": {"status": "ready", "bytes_status": "partial", "estimated_bytes": 0, "event_channel_items": 0, "event_channel_bytes": 0},
      "inspect": {"status": "ready", "bytes_status": "partial", "estimated_bytes": 0, "oxc_fact_entries": 0, "oxc_fact_payload_bytes": 0},
      "semantic_worker_bytes": 0,
      "semantic_overlay_bytes": 0,
      "callgraph_admission_bytes": 0,
      "symbol_table_bytes": 0,
      "attributed_bytes": 0,
      "evictable_bytes": 0,
      "lsp_children": {"count": 0, "rss_bytes": 0}
    }
  },
  "owners": {
    "complete": false,
    "not_estimated": ["allocator_bookkeeping_and_uninstrumented_owners", "route_order.body_spare_capacity_shared_bodies_and_frames_outside_route_queue"],
    "skipped": [],
    "route_order": {"status": "ready", "bytes_status": "partial", "estimated_bytes": 4096, "routes": 1, "queued_frames": 2, "queued_frame_bytes": 1024, "pending_terminals": 1}
  },
  "process": {
    "phys_footprint_bytes": null,
    "rss_bytes": 0,
    "allocator_slack_bytes": 0,
    "allocator_slack_label": "address-space slack: allocator-mapped bytes minus in-use bytes; includes free pages already returned to the OS, so it is not resident memory",
    "allocator_observation_age_ms": 12,
    "malloc_default_zone": {"status": "unavailable", "reason": "requires_macos_default_zone", "age_ms": null},
    "jemalloc": {"status": "measured", "accounting_source": "jemalloc", "allocated": 1024, "active": 2048, "resident": 4096, "retained": 0, "age_ms": 12},
    "sqlite_bytes": 0,
    "reusable_parser_pools": {"status": "ready", "bytes_status": "partial", "estimated_bytes": 0, "threads_with_parsers": 0, "parsers": 0},
    "shared_semantic_base_bytes": 0,
    "semantic_arena_bytes": 0,
    "semantic_resident_chunks": 0,
    "semantic_arenas": [
      {"storage": "/storage", "family": "<family>", "runs": 0, "chunks": 0, "bytes": 0}
    ],
    "owners_attributed_bytes": 0,
    "total_attributed_bytes": 0,
    "unattributed_bytes": 0,
    "unattributed_in_use_bytes": 1024,
    "last_relief_at_ms": null,
    "last_relief_source": null,
    "last_relief_allocator_accounting_bytes": 0,
    "last_relief_allocator_accounting_source": "jemalloc_stats_resident_drop",
    "last_relief_rss_drop_bytes": null,
    "last_relief_phys_footprint_drop_bytes": null,
    "last_relief_phys_footprint_before_bytes": null,
    "last_relief_phys_footprint_after_bytes": null
  }
}
```

`roots` is never capped. Before the first successful health-worker census,
`roots` is null, not an empty map: no roots have been measured. Process I/O can
still be present because its kernel counters do not require the executor. A
contended scheduler retains the last successfully sampled memory census rather
than replacing it with an empty one; the accompanying `health.check` metrics
describe its freshness with `stale`, `stale_reason`, `generated_at_ms`, and
`age_ms` (see [health freshness](health-freshness.md)).

`semantic_worker_bytes` is the private index payload
owned by semantic refresh threads for that root and is **already included** in
`planes.semantic` and the attributed totals. It sums overlapping retiring and
replacement workers until they exit; detaching a worker handle does not erase
its allocation. Shared bases contribute zero to this field and remain counted
once in the process shared-base total. Estimates update on worker creation and
after each refresh (including failed refreshes); transient in-flight buffers,
allocator capacity/size-class overhead and embedding models are not included.
The richer status semantic estimate separates `serving_index_bytes` and
`worker_index_bytes`.

`process.owners_attributed_bytes` is the sum of the process-wide `owners` rows
that no root's planes count, and is included in `total_attributed_bytes` and in
both unattributed residuals. `live_checkouts`, `live_checkout_engines` and
`live_generations` are left out of it: they restate bytes the root rows
already hold. The `total_attributed_bytes` in `health.check` metrics does not
include `owners_attributed_bytes`.

`callgraph_admission_bytes` is what the root keeps of its recent read policies:
which files each may read through the call graph, for the root's own checkout
and for the side copies it opened. It is **already included** in
`planes.callgraph`. The rules that identify each policy are not counted, so
while the root keeps any policy the plane is `partial` and names
`admission_policy_rules`.
`symbol_table_bytes` is the lookup storage of the root's private symbol cache,
by its capacity, and is **already included** in `planes.symbols`. Published
outlines are read on demand and their rows are not owned by this cache. Idle
eviction releases the root's parser data, so an evicted root reports zero for
each.

`exact_memo` attributes the root's retained exact-search candidates, duplicate
evidence descriptors, file digests, and key/presence metadata. It estimates
backing capacities, not only live element counts, without reading source files.
The exact-result payload budget is 8 MiB per root context; literal-presence
answers and retired poison keys have separate 1 MiB budgets. Entry-count limits
remain in force. A new generation retires the old generation of the same query,
tests flag and evidence scope. An oversized result is served in full without
being retained: these are cache limits, never ranking-input or result limits.
Idle artifact eviction releases the memo; a busy verifier defers non-blocking
eviction. In-flight verification and pages still held by readers after eviction
are explicitly outside this retained-cache estimate.

`compression_filters` attributes each root's private registry tables, strings
and vectors. Shipped filters share immutable compiled regex engines across all
roots; user/project overrides are still loaded independently on each reset.
The regex library does not expose engine allocation sizes, so compiled engines
remain an explicit estimation gap, not a guessed per-pattern byte count.
The root's `attributed_bytes` includes both cache estimates, plus the bash and
LSP estimates now also exposed in each root row's `planes` JSON object.

Each root's `lsp` object itemizes the in-process estimate already included in
`planes.lsp`. `manager_bytes` counts the manager, client and startup records;
`document_store_bytes` covers metadata in all of its per-server document stores;
`diagnostic_store_bytes` covers its shared store of reports from **all** servers.
`pending_event_bytes` counts pending diagnostic observations, startup deliveries,
events deferred during startup, and queued watched changes. `event_channel_items`
and `event_channel_bytes` report the separate reader-to-manager event queue at
sample time without consuming it. `push_pull_bytes` counts the per-file Rust
push/pull caches, their diagnostic vector elements, and markers for reports
whose source content is unproven. These estimates omit nested event and push/pull
payloads (such as strings and JSON), client I/O and pending requests, other
manager maps, and container overhead. Child server resident set size (RSS) is
separate in `lsp_children`: it is not part of AFT's own footprint.

The root's `inspect.oxc_fact_payload_bytes` counts the OXC facts retained in
Inspect's cache, and is already included in `planes.inspect`. It estimates
the fact records, top-level strings and paths, and occupied slots in their
collections. Nested strings and collections, spare capacity, and cache indexes
are not included. The census reads a running subtotal, not the fact records
or source files. SQLite bytes are attributed separately, at process level.

`process.reusable_parser_pools` counts worker threads with retained parsers and
their language-specific parser entries. Its `estimated_bytes` includes the Rust
pool objects and occupied map slots, once for the process, not once per root.
This is a partial lower estimate: tree-sitter's native parser allocations, hash
table spare capacity, empty pools, other parser instances and retained syntax
trees are not measured. `planes.parser_pool` refers to root-owned parsers and
does not include these shared pools.

With views enabled, a root serves semantic search from its checkout view.
`semantic_overlay_bytes` is that view's own overlay (replacement entries not
yet folded into a generation) and is **already included** in
`planes.semantic`. The vectors the view reads live in its family's arena,
which every view of the family shares. Each family's arena is reported once in
`process.semantic_arenas` (`runs`, `chunks`, `bytes`, largest first); their sum
is `semantic_arena_bytes`, counted once in `total_attributed_bytes`.
`semantic_resident_chunks` is the number of resident chunks, one embedding
vector each, for comparison with allocator block counts. When the idle reaper
evicts a root, it also releases the root's semantic view: the arena drops the
runs no other view of the family still reads, and the root's next semantic
query reports that semantic search is reloading until the view is loaded again.

With the data layer on, each root's checkout in it is counted in the planes
that read it: the text plane's bytes in `planes.search`, the call graph's in
`planes.callgraph`, and meaning search's in `planes.semantic`, each also named
`data_layer_bytes` in that plane's detail. `planes.data_layer` is what those
planes share: the checkout state lists (the publication's, the current one
while edits are recorded, and the ones the call graph's engine and its last
refresh resolved over), each edited path's record, and the publication's open
segments and snapshot. Until the older index stores (the trigram search
index, the semantic index and the call-graph store) are removed, a plane adds
what its older store holds to what the data layer holds for it, since both
hold memory. The row's `data_layer` object itemises
the figures (`search_bytes`, `callgraph_bytes` with `callgraph_engine_bytes`
among them, `semantic_bytes`, `text_overlay_bytes`) and the counts behind them;
the first three are already in their planes, not more to add. What each part
holds:

- text: the publication's per-path text membership and section handles, each
  published path's memoised text-index status, the overlay of edited contents'
  trigram references, and the text members trigram lookups share;
- call graph: the publication's stored slices with every slice decoded so far,
  the graph served with the files resolved since laid over it, the last
  refresh's parses and resolutions, the dead-code snapshot (unless
  `aft_inspect`'s projection holds the same one: `planes.callgraph_projection`
  counts it then), edited files' parse records or pending source metadata,
  and the incremental engine's decoded parses and resolutions, bound files,
  and the inputs of each pass;
- meaning: the vector generation the plane loaded (its snapshot, the index of
  every vector's text digest, each chunk map's holder, the segments it opened)
  and the members of the view it searched last. The vectors themselves are
  read through the block cache, and a local embedding model is counted once
  for the process with the embedding sessions.

Unpublished trigrams and retained source buffers are shared by content. The
root rows count their own path entries and metadata; the process owner
`unpublished_overlay_contents` counts each shared allocation once. Its
`trigram_payload_bytes` and `source_payload_bytes` separate live contents from
`registry_bookkeeping_bytes`, which includes weak slots that can outlive the
contents. On worker-only checkouts, pending source normally has no retained
buffer. A reader rereads it and checks the recorded digest before using it.
Shared buffers are freed when their last holder is gone, so they are not
charged to a single root's evictable bytes. Contended registry shards are left
out and reported as `locked_shards`.

The block cache every checkout reads through is shared, so it is counted once,
in `process.data_layer_block_cache_bytes` (with `data_layer_block_cache`:
`resident_bytes` of block data within `budget_bytes`, block and hit counts);
its figure includes cached blocks and lookup tables, decoded call-graph slices,
and the shared symbol-table registry. The symbol-table fields distinguish:

- `symbol_table_keep_set_budget_bytes`: the 64 MiB payload budget for the
  recently read outlines. `symbol_table_budget_bytes` is an alias.
- `symbol_table_keep_set_payload_bytes`: estimated payload inside that set.
  `symbol_table_kept_bytes` is an alias.
- `symbol_table_live_outside_keep_set_payload_bytes`: estimated payload of
  tables held by in-flight readers after they leave the keep-set. Demoting a
  table does not free its readers. Root cache entries do not hold these rows.
- `symbol_table_registry_bookkeeping_bytes`: estimated weak-slot map and
  strong-reference keep-set bookkeeping. Weak slots may outlive their payload;
  a root can also retain a weak reference for its derived outline facts after
  a slot is swept. That reference can keep the vector header, not its rows;
  headers whose slots were swept are not estimated.

`symbol_table_bytes` is the two payload figures plus bookkeeping, excluding
the budget. It is already included in the process block-cache estimate, not an
additional number to add. If the symbol-table lock is busy, the cache estimate
is partial and omits the symbol-table counters.

Every data-layer figure is measured, not estimated from counts: the census
walks the live structures and adds up what each part owns on the heap, from
the containers' own lengths and capacities (a string or vector its capacity
times its element size; a hash map the table its capacity allocates; a shared
allocation once however many places hold it). Two limits are stated rather
than guessed around: a B-tree map is counted as full nodes, because the
standard library does not say how full its nodes are, so its figure is a lower
bound; and the allocator's own bookkeeping is not counted. The walk never
waits for a lock: a part another thread holds is left out, counted as
`locked_parts`, and named in `not_estimated`, which makes the figure
`partial`. When the idle reaper releases a root's checkout, its next census
reports `bound_checkouts: 0` and no data-layer bytes.

`evictable_in_ms` is null while a root has a bound
route, and otherwise is the configured root idle TTL minus its request age
(clamped at zero). `evictable_bytes` is the artifact, symbol, inspect and
data-layer checkout data released by the idle reaper, not a second estimate.

`allocator_slack_bytes` is address-space slack: allocator-mapped bytes minus
bytes in use. It is not resident memory. Allocators return free pages to the OS
without unmapping them (glibc `malloc_trim` uses `madvise(MADV_DONTNEED)`
inside the heap; macOS libmalloc marks pages reusable), and neither says which
free pages are still resident, so slack can exceed RSS. The same figure appears
as `retained_slack_bytes` in status and as `allocator_slack_bytes` (tagged
`allocator_slack_kind: "address_space_not_resident"`) in the health rollup.
`unattributed_bytes` is the signed difference between the kernel footprint
(RSS if the footprint is unavailable) and `total_attributed_bytes`. It does
not subtract address-space slack, which is not a resident measure.
`unattributed_in_use_bytes` is the signed difference between the allocator's
in-use bytes and `total_attributed_bytes`. Compare it with the footprint/RSS
residual to distinguish growing live allocations from retained pages or other
mappings. Either residual may be negative: the estimates are not synchronized,
and the attributed total can include memory outside the allocator being read.
An unavailable basis yields null, not zero.

On macOS, `process.malloc_default_zone` reports `blocks_in_use`, `size_in_use`
and `size_allocated` from one `malloc_zone_statistics` call on the default zone,
not a census of every malloc zone. On Linux, `process.jemalloc.allocated` and
`.resident` report jemalloc `stats.allocated` and `stats.resident` from the same
sample as `active` and `retained`. Jemalloc resident is allocator accounting,
not kernel RSS. The in-use residual uses `size_in_use` or `allocated`, respectively.
Each allocator row reports `status: "measured"` with `age_ms`, or
`status: "unavailable"` with a `reason`; age is null if no sample was taken.
The management reply reuses the health worker's observations without taking
another allocator sample.

### Diagnostic owner counters

`owners` compares selected long-lived structures without identifying their
roots, tasks, sessions, frame bodies, or call arguments. These estimates can
overlap the attributed planes or each other: **do not sum them or add them to
`total_attributed_bytes`**. `complete` is false and `not_estimated` names
the omissions. A busy owner appears in `skipped`; if none of its instances
could be sampled, its `estimated_bytes` is null. A partial estimate covers
only sampled instances. No owner counter waits for a contended lock.

| Owner | What the counters cover |
|---|---|
| `root_commit_cache`, `artifact_cache_key_memo` | Root histories, backing slots where exposed, and retained path, configuration and identity metadata. |
| `bound_checkout_roots`, `project_content_storage_roots` | The root histories and retained path storage, including roots that were never bound or are no longer active. |
| `path_names` | The table of file paths that every checkout's per-file lists share: the names' bytes and the table itself. The lists' own figures in the root rows leave the names out. `entries` includes names nobody uses that wait for the table's next sweep; `locked_parts` counts the parts of the table that were in use and are not in the figure. |
| `file_lists` | The parts of the checkouts' per-file lists that checkouts with the same files share: where each file's stored call graph is, its text chunks with a vector, and its symbols. `planes.semantic`, `planes.callgraph` and `planes.symbols` count only the small part of these lists that is a checkout's own. `prepared_member_bytes` is what the most recent meaning searches of all checkouts prepared, at most 16 MiB. |
| `vector_indexes` | The tables that find a vector by its text and a file's chunks by its content, for each set of vector files that open checkouts read. Checkouts that read the same set share one, so `planes.semantic` leaves them out. |
| `callgraph_files` | What call-graph engines keep of files the stored graph holds: their parses, method-call inputs and bound surfaces. Engines with the same facts about a file share it, so `planes.callgraph` and `live_checkout_engines` leave these out. The engines' memory budget counts them once for all engines. |
| `unpublished_overlay_contents` | Shared source buffers and trigrams of unpublished changes, plus their weak registry bookkeeping. Root rows leave these allocations out. |
| `applicability_root_metrics`, `applicability_completed_snapshots` | One metrics row per observed root; separately, bytes of completed discovery snapshots. The budget charge also includes lookup keys, cached answers, copied config and per-root scan coordination. Evicting an idle root drops its snapshots; one still in use goes when its last use ends. |
| `shell_task_records`, `shell_persisted_artifact_owners`, `shell_task_read_records` | Task records and scope memberships, active/terminal counts, and the two ownership/read caches. A record includes its row write order and every copy of its artifact paths. The estimates include lengths of owned metadata buffers but not their contents, disk data, or nested runtime state. |
| `step_order`, `route_order` | Active and recent step maps and custody queues; the route `queued_frame_bytes` is the sum of body lengths still held in the route queue, not frames already passed to the writer or held by settlement tasks. |
| `search_exact_text`, `search_matching_lines` | The two process-wide caches of normalized file text that `aft_search` keeps between requests, by the bytes charged against their 64 MiB and 32 MiB budgets. |
| `tool_schemas` | Tool catalogs and compiled argument validators, built once at start. Each is measured as the bytes its construction left allocated; `unmeasured` counts those built without an allocation meter. |
| `inspect_file_metrics` | The line counts `aft_inspect` keeps for the files of every folder it scanned: its table and the paths. The reasons for skipped files are not counted. |
| `allocator_rounding` | What the allocator adds by rounding each block up to a size it hands out: the blocks in use times 12 bytes, the mean measured over AFT's own allocations. macOS only, since only its allocator says how many blocks are in use. |
| `runner_status_sessions` | Live sessions, routes, and retained status segments including rendered bytes. |
| `live_checkouts`, `live_checkout_engines`, `live_generations` | Live objects, including generations retained by a reader after replacement. Checkout and engine bytes reuse existing index-walk estimates; unopened or unwalked payloads are not guessed. Generation bytes count shallow storage, not shared index payloads. |
| `detached_drop_queue` | Outstanding detached idle-release jobs and old publications held by the kept-graph worker. `oldest_age_ms` is the age since that work was handed off, and bytes are the last known checkout estimate or shallow generation estimate at handoff. Other resources released by those jobs are not estimated. |

The `last_relief_*` fields separate the relief request, allocator accounting and
observed process memory. Only Linux runs relief passes. macOS offers only
`malloc_zone_pressure_relief`, which was measured to return nothing, so AFT does
not call it: there every field is null, except
`last_relief_allocator_accounting_bytes`, which is 0.

`last_relief_at_ms` is the monotonic timestamp of the latest completed request,
in milliseconds since allocator telemetry began, and `last_relief_source` is
`refresh_fallback`, `checkout_teardown` or `periodic`. The first two request
relief off the routing loop, each at most once every 30 seconds. The timestamp
and source are null until a request has completed.

- `last_relief_allocator_accounting_bytes` is what the allocator's own
  accounting says; `last_relief_allocator_accounting_source` names it. On Linux
  (`jemalloc_stats_resident_drop`) it is the drop in jemalloc `stats.resident`,
  not kernel RSS.
- `last_relief_rss_drop_bytes` is the observed RSS drop across the pass
  (floored at zero), or null when there are no before/after readings.
- `last_relief_phys_footprint_drop_bytes`,
  `last_relief_phys_footprint_before_bytes` and
  `last_relief_phys_footprint_after_bytes` are null: only macOS reports a
  footprint, and it runs no passes.

On Linux the periodic pass triggers
on at least 1 GiB of allocator address-space slack, at most once every five
minutes. Because slack does not fall when pages are returned by
madvise, a daemon that once crossed the line keeps running a pass every five
minutes; that cadence is bounded and each pass returns what was freed since the
last one, so the trigger was left as is.

`aft profile --memory` renders this contract when supplied a daemon census. In
standalone mode it reports that no shared process exists to attribute rather
than fabricating a census. The `ck health aft --memory` client can delegate to
this operation and render the same payload.

# AFT concurrency limits

These are AFT's production defaults in CortexKit. A process-wide limit is shared by all projects and sessions in one AFT process.

## Executor and builds

| Limit / key | Value and bound | Source |
|---|---|---|
| `ExecutorConfig::default().pool_size` | `clamp(available_parallelism - 1, 2, 8)` (fallback CPU count 2); general executor threads, effective range 2–8. | `crates/aft-base/src/executor/mod.rs` |
| `BIND_RESERVE_WORKERS` | 2 additional RouteBind-only threads, no general work uses them. Bind writer promotion after 500 ms (`BIND_PROMOTION_AGE`), other interactive writers after 6 s. | `crates/aft-base/src/executor/mod.rs` |
| `Lane`, `JobClass` | Seven lanes, one row each below; two classes: `Interactive`, `Maintenance`. Read/actor cap defaults `clamp(pool_size-1,1,4)`; heavy permits `clamp(pool_size-1,2,3)` (effective heavy cap 1–3, leaving a general worker). | `crates/aft-base/src/executor/mod.rs` |
| `Lane::PureRead` | Read-only tools can run together, up to `read_cap` per project root. They wait while a change holds the root's exclusive lock. | `crates/aft-base/src/executor/mod.rs` |
| `Lane::SerialLspStatus` | LSP and status work under the shared gate; one at a time per root. | `crates/aft-base/src/executor/mod.rs` |
| `Lane::HeavyInit` | Lazy index and cache builds; each needs a process-wide heavy permit, no epoch gate. | `crates/aft-base/src/executor/mod.rs` |
| `Lane::Mutating` | Tool mutations and configure; a writer barrier that drains the root's readers and holds the exclusive gate. | `crates/aft-base/src/executor/mod.rs` |
| `Lane::MaintenanceCommit` | Maintenance that changes only its subsystem's state, under the shared gate; one at a time per root. | `crates/aft-base/src/executor/mod.rs` |
| `Lane::ProviderMetadata` | Tool catalogs, role descriptions and grants on the 2 reserved provider workers (`PROVIDER_RESERVE_WORKERS`); one at a time per root, no epoch gate. | `crates/aft-base/src/executor/mod.rs` |
| `Lane::CallLedger` | Call-ledger rows for keyed calls and scope ends on general workers; one at a time per root in submission order, no epoch gate or writer wait. | `crates/aft-base/src/executor/mod.rs` |
| `interactive_reserve`, `maintenance_cap` | Reserve 2 general threads when pool ≥4, else 1; maintenance in flight ≤ `max(1, pool_size - reserve)` = 1–6. | `crates/aft-base/src/executor/mod.rs` |
| `MAINTENANCE_QUEUE_CAP`, `MaintenanceCoalesceKey` | Up to 512 queued maintenance jobs per project actor. AFT combines duplicate watcher, language server, index, and settings work by root and job key. If the queue is still full, it refuses the new job. | `crates/aft-base/src/executor/mod.rs` |
| `DEFAULT_COLD_BUILD_LIMIT`, `GLOBAL_COLD_BUILD_LIMITER` | 2 concurrent cold builds **process-wide** (test build 1024); waiting maintenance/inspect/standing classes share slots, root-aware requests may share a permit. | `crates/aft-base/src/cold_build_limiter.rs` |
| `WARM_SEARCH_RELOAD_LIMIT` | 4 concurrent warm search-index parses/verifications **process-wide**, isolated from cold builds. | `crates/aft-tools/src/commands/configure.rs` |

## CortexKit service connection

| Limit / key | Value and bound | Source |
|---|---|---|
| `ROUTE_BIND_DEADLINE` | A pending bind has 10.5 seconds before AFT refuses it. An overdue bind can name the reader or writer holding it up. The service relay allows 12 seconds. | `crates/aft-subc/src/subc/route_bind.rs` |
| `MODULE_DRAINING_WINDOW_CAP` | AFT uses the deadline from the service, up to 120 seconds. Streams end, held shell calls detach, and AFT lets ordinary tool calls and binds finish within the time left. | `crates/aft-subc/src/subc/drain.rs` |
| Module exit | After draining, AFT gives index writes and language server shutdown a bounded wait. The exit tail reserves up to 250 ms for the durable log and ONNX Runtime shutdown. | `crates/aft-subc/src/subc/shutdown.rs` |
| Startup readiness | The manifest starts unready. AFT allows 10 seconds for a normal warm-up or 90 seconds for a swap candidate while the current process serves calls. | `crates/aft-subc/src/subc/readiness.rs` |

## Tool calls, bash, storage, relay, LSP

| Limit / key | Value and bound | Source |
|---|---|---|
| `inspect.diagnostics_timeout_ms` | 120 seconds by default, clamped to 10–600 seconds. The whole request shares this deadline. The separate `inspect.tier2_pass_timeout_ms` defaults to 600 seconds. | `crates/aft-base/src/config.rs`; `crates/aft-tools/src/commands/inspect.rs` |
| `FIRST_SEARCH_INDEX_LOAD_WAIT_BUDGET` | 2.5 s first `search` wait for a concurrently loading index. | `crates/aft-tools/src/commands/semantic_search/mod.rs` |
| `AFT_CALLGRAPH_BUILD_WAIT_MS` | 0 ms default (async `Building`), optional environment milliseconds; inline wait for a cold callgraph build; no production clamp found. | `crates/aft-engine/src/context.rs` |
| `DEFAULT_BG_TIMEOUT`, `foreground_wait_window_ms` | 30 min default command runtime, configurable per bash command by `timeout`; 15 s default foreground auto-promotion window (internal setting); `wait:true` can wait until command exits. | `crates/aft-shell/src/bash_background/registry/mod.rs`; `crates/aft-base/src/config.rs`; `crates/aft-tools/src/commands/bash_orchestrate.rs` |
| `bash.watch_sync_max_ms`, `MAX_WATCHES_PER_TASK` | The main-session sync wait is capped at 120 seconds by default (range 1–1800 seconds). A task accepts up to 8 watches. | `crates/aft-base/src/config.rs`; `crates/aft-base/src/task_watches.rs`; `crates/aft-tools/src/commands/bash_watch.rs` |
| Bash output and watchdog | Final 16 KiB (6 KiB head/10 KiB tail); running preview 8 KiB; raw/structured reply 50 KiB; compression input 10 MiB (4+6 MiB); watchdog tick 500 ms. Foreground orchestration polls every 100 ms **off executor workers** between short read jobs. | `crates/aft-shell/src/bash_background/output.rs`; `crates/aft-shell/src/bash_background/watchdog.rs`; `crates/aft-subc/src/subc/mod.rs` |
| `STEADY_BUSY_TIMEOUT`, deferred `open` | SQLite aft.db busy timeout 5 s; deferred open/migration retries for 10 s, backoff 10–200 ms, per-attempt initialization busy wait ≤100 ms; single-attempt request path uses `TOOL_RETRY_BUSY_WAIT=250 ms` and does not repeat deferred wait. | `crates/aft-db/src/db/mod.rs` |
| `FOLD_BUSY_WAIT`, maintenance cadence | Ledger fold SQLite wait 250 ms and try-lock of process DB mutex; failed folds remain pending for next run, at most once/minute in production. | `crates/aft-db/src/db/write_ledger.rs`; `crates/aft-db/src/db/mod.rs` |
| Retention | Database cleanup removes eligible command records older than 7 days after completion; compression raw events 30 days, batches 500, mutation mutex budget 100 ms with 50 ms busy wait, count lock retry 10 ms, skipped sweep retry after 5 s; ledger 7 days; named checkpoints 14 days. | `crates/aft-db/src/db/bash_tasks.rs` (`TERMINAL_ROW_RETENTION_AGE_MS`); `crates/aft-db/src/db/compression_events.rs`; `crates/aft-engine/src/write_ledger.rs`; `crates/aft-edit/src/checkpoint.rs` |
| `gh` relay | Setup has 5 seconds. After setup the exchange has one budget: 30 seconds for reads or 210 seconds for writes. Transient retries share that budget and reuse the same request nonce. | `crates/aft-github/src/gh_shim_relay_client.rs` |
| LSP | Stdin enqueue + write acknowledgement ≤250 ms, on a per-server writer thread with one queued frame. Interactive response 8 s; initialize response ≤30 s (caller-owned shorter timeout accepted), shutdown request 5 s. Post-edit collection has a whole-call budget ≤10 s, including startup/manager contention, with at most one collector per context. Timeouts quarantine a live client until it sends another message, without killing it. `idle.lsp_ttl_minutes` default 10, clamped 1–10; newly spawned unclaimed child orphan grace 10 s. | `crates/aft-inspect/src/lsp/writer.rs`; `crates/aft-inspect/src/lsp/client.rs`; `crates/aft-engine/src/context.rs`; `crates/aft-base/src/config.rs`; `crates/aft-inspect/src/lsp/child_registry.rs` |

## How the limits fit together

| Work | How its limit applies |
|---|---|
| RouteBind vs service relay | The 10.5-second AFT bind deadline leaves time for the writer queue and socket before the 12-second service deadline. |
| Startup | A normal start aims to warm up in 10 seconds. A swap candidate can warm up longer while the live module still serves calls. |
| Drain | AFT uses the service deadline, subject to its own cap. Streams and held shell waits end first; ordinary calls can keep running during the drain. |
| Process exit | Index flushing and language server shutdown are bounded separately after the drain. |
| Tool execution vs client timeout | A client can stop waiting before an inspect or shell request reaches its own limit. These limits are not transport timeouts. |

## Shared admission limits

- Cold builds and warm search reloads have process-wide limits. The executor also has shared worker and maintenance limits.

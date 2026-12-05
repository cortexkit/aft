# Engine boundary

| Item | Owner | Engine boundary |
|---|---|---|
| Output compression, filter registry and built-in TOML filters | `aft-compress::compress` | `AppContext` owns the shared filter registry for the project. `aft_engine::compress` remains a compatibility re-export. |
| URL fetching, secret consent and the local secret proxy | `aft_net::{url_fetch, secret, secret_proxy}` | `aft_engine` and `aft` still expose all three modules; the daemon consent adapter stays in `aft-subc`. |
| List surfaces, search query shapes and ONNX Runtime pinning | `aft_index::{list_surfaces, query_shape, ort_pin}` | The engine re-exports these modules. The shared envelope type stays in `aft_base::list_envelope`. |
| Fleet status and the worker jail canary | `aft_github::{fleet_status, worker_jail_canary}` | The engine re-exports both modules. |
| Shared process lifecycle | `aft_inspect::process` | The shell also uses it for background processes; the shared process identity type stays in `aft_base::process_identity`. |
| ENGRAM storage catalog | `aft_engine::engram_catalog` | The engine writes the catalog at storage lifecycle boundaries; `aft` re-exports it. |

The engine owns the late-result bus and its notice-view readiness gate. It
tracks durable acknowledgments for the `nv1:` entries in the existing view
snapshot hook. The gate queues `PullRecord`, which is only an ID and bytes;
`aft-subc` re-exports it from `subc::rich_ui::notices` and owns the notice
protocol, admission and record encoding.

The engine display retry hands a due record to the existing announce hook.
`aft-subc` checks notice writer capability and the engine's discovered display
reader before persisting or publishing a notice. The engine still owns retry
completion and backoff. The engine depends on neither the daemon nor the tool
handlers.

The read trace lives in the engine so revision reads and tool handlers record bytes in the same per-call scope.

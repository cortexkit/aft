# Engine boundary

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

Local-secret output masks are shared by the shell registries under one `App`.
The engine gives daemon startup an existing database handle for card recovery
only when there may be pending cards. Card recovery, approval and process
launch remain with their respective owners.
`aft-compress` owns shell output compression and the filter registry. `aft-index`
owns the list-envelope surface registry and adapters, query classification
(`query_shape`), and ONNX Runtime library pinning (`ort_pin`). `aft-net` owns
`url_fetch`, `secret`, and `secret_proxy`. `aft-github` owns the worker-jail
canary (`worker_jail_canary`). The engine re-exports these modules to preserve
their public import paths; workspace callers use the owning crates directly.
`aft-inspect` owns process-group supervision (`process`). The engine's existing
`bash_background::process` path exposes the shell module, which re-exports
the shared process helpers from `aft-inspect`.

The engine owns `engram_catalog`, which describes the storage root for ENGRAM
backup. Harness folder labels come from `aft-base::harness`, where cache
location code also uses them.

The engine owns the language server install coordinator and publishes the set of
usable cache folders. `aft-lsp-install` owns installation and cache verification;
it depends on `aft-base` and third-party crates only. Language server managers
in `aft-inspect` consume the shared installer state without depending on the
installer crate.

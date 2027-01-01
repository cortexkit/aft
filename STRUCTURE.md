# Codebase Structure

A directory map. How the pieces work together is in
[ARCHITECTURE.md](ARCHITECTURE.md). For individual files, search the code:
it stays current and this document does not list them.

## Top level

```text
crates/aft/            `agent-file-tools`: the `aft` binary and library facade, auxiliary binaries, examples, integration tests
crates/aft-tools/      Native CLI, tool-call pipeline, and command handlers
crates/aft-subc/       Subc daemon integration and tool catalog assets
crates/aft-engine/     Runtime composition: project contexts, lifecycle, coordination and compatibility paths
crates/aft-edit/       Edits, formatting, hashline, patches, backups and checkpoints
crates/aft-index/      Search, indexes, embeddings, list-envelope surfaces and file watchers
crates/aft-inspect/    Inspection, language servers and alert state
crates/aft-lsp-install/ Managed language server installation
crates/aft-github/     GitHub reads, the gh shim, worker-jail canary and worker broker client/protocol
crates/aft-shell/      Shell tasks, sandbox spawning, remote execution and worker broker provisioning
crates/aft-mxc-launch/ Windows sandbox launcher program
crates/aft-base/       Shared foundation: protocol, config, executor, locks and process-group supervision
crates/aft-compress/   Shell output compression, declarative filters and the bash output list envelope
crates/aft-net/        URL fetching, secret consent, the secret proxy and local-secret policy
crates/aft-db/         SQLite stores (`aft.db`), access policy, sandbox profile, write ledger
crates/aft-documents/  Document text and source locations, reader subprocess and content-keyed cache
crates/aft-parse/      Syntax parsing, grammars, imports, fuzzy/line matchers, call-graph resolution
crates/aft-store/      Index store formats: segments, family lifecycle, text, content records, call graph, vectors
crates/aft-tokenizer/  Standalone Claude token-counting library
crates/secret-rules/   Secret placeholder grammar, key location rules, response scrubbing
crates/aft-fake-lsp/   Fake language server used by LSP tests
packages/              TypeScript workspace (plugins, bridge, CLI, platform binary packages)
tests/                 Cross-platform end-to-end suites (docker, macos-e2e, windows-e2e, pi-rpc)
test-vectors/          Shared contract vectors read by Rust and TypeScript tests
grammars/              Pinned tree-sitter grammar builds (Luau, SystemVerilog, HLSL) and their provenance
benchmarks/            Search, retrieval, and compression benchmarks
scripts/               Release, card staging, validation, governed-doc alignment, telemetry
docs/                  User and design documentation (tools, config, CLI, design notes, investigations)
licenses/              Third-party license texts and component list for release notices
spec/                  Feature-config specification material
spikes/                Throwaway prototypes kept for reference
assets/                Generated config schema and settings declaration, repository images
.github/workflows/     CI, release, and PR gate workflows
```

## `crates/aft/src/`

```text
bin/               Auxiliary binaries (hashline schema artifact generator)
dispatch.rs        Routes each request to its command handler
lib.rs             Re-exports the tools, daemon, and lower-crate modules at their existing aft:: paths
main.rs            Process entry point
pipe/              Standalone NDJSON loop
startup.rs         Process startup and mode selection
```

`crates/aft/tests/` holds the Rust integration suites, compiled as a few test
binaries (`integration`, `rest`, `engine`, `semantic`, `alert`,
`list_envelope`, `watcher_integration` and some single-purpose ones listed in
`crates/aft/Cargo.toml`), plus `crates/aft/tests/fixtures/` and
`crates/aft/tests/helpers/`. The `aft-test-scope-owner` binary is in
`crates/aft/tests/helpers/scope_owner.rs`; example targets are in
`crates/aft/examples/`.

## `crates/aft-tools/src/` and `crates/aft-subc/src/`

`aft-tools` (library `aft_tools`) owns `cli/` (native subcommands) and
`commands/` (protocol command handlers, with `commands/tool_call.rs` as the
agent tool entry). The pipeline shared by standalone and daemon mode lives in
`run_tool_call.rs`, `subc_translate.rs`, `subc_format.rs`,
`response_finalize.rs`, `bounded_io_command.rs` and `tool_output.rs`.
`data_layer.rs` adapts the runtime's index layer and exposes the
`trace_measure::run` runner in `trace_measure_run.rs`.

`aft-subc` (library `aft_subc`) owns `subc/`: daemon binds, trust, tool-provider
registration, remote calls, scopes, code mode, consent, push notifications,
graceful shutdown, and health checks. It embeds the
[tool schemas](crates/aft-subc/src/subc_tool_schemas.json) and
[tool presets](crates/aft-subc/src/subc_tool_presets.json).
`aft-subc` depends on `aft-tools`, not the reverse. See the
[boundary inventory](crates/aft-tools/BOUNDARY.md) for shared interfaces and test
fixtures.

## `crates/aft-engine/src/`

`context.rs` and `context/` hold `AppContext` and its coordination logic.
The engine keeps these runtime modules and re-exports the area implementations
at their existing `aft_engine::` paths:

- Lifecycle and state: `config_live/`, `database_open/`, `db/`,
  `runtime_drain/`, `status_snapshot.rs`, `runtime_registry.rs`,
  `stale_storage.rs` and `engram_catalog.rs` (the ENGRAM backup catalog).
- Per-project wiring: `context_index_host.rs` and `context_shell_host.rs` adapt
  the runtime for the index and shell crates; `bash_rewrite/` dispatches
  rewrites, `bash_changed_files.rs` connects shell changes to file watchers, and
  `data_layer/` connects index exactness checks to the context.
- Runtime features: `parent_search/` coordinates child repositories,
  `page_collect/` builds page snapshots, and `lsp_install/` runs the language server install
  coordinator.

Dependency-direction and source-input checks live in `crates/aft-engine/checks/`.

## Area crates

Area implementations and their unit tests live below the engine, in:

| Source directory | Main modules (relative to the source directory) |
|---|---|
| `crates/aft-edit/src/` | `edit/`, `format.rs`, `patch/`, `hashline/`, `backup/`, `checkpoint.rs` and `agent_data/` for session data; `imports/` re-exports the parser and keeps edit-side tests |
| `crates/aft-index/src/` | `data_layer/` for checkout indexes; `grep_executor/`, `search_b2/` and `search_state/` for search; `semantic_index/`, `local_embed/` and `synapse_embed/` for embeddings; `watcher_backend/` and `watcher_filter/` for file changes. `callgraph_store/` and `grammar/` re-export the parser crate and keep index-side tests |
| `crates/aft-inspect/src/` | `inspect/` for scanners and cross-file analysis; `lsp/` and `lsp_hints.rs` for language servers; `alert_state.rs` for accepted diagnostic snapshots |
| `crates/aft-lsp-install/src/` | `tables.rs` and `relevance.rs` for server discovery, `version.rs` for release selection, `cache_paths.rs` and `digest.rs` for installed artifacts |
| `crates/aft-github/src/` | `github_read/`, `gh_shim/`, `gh_shim_relay/`, `gh_shim_speech/`, `gh_shim_ticket.rs`, `worker_jail_canary.rs` and the broker client in `gh_shim_worker_broker.rs` |
| `crates/aft-shell/src/` | `bash_background/`, `bash_rewrite/`, `bash_permissions/`, `bash_db_hints/`, `bash_changed_files/`, `agent_child_env.rs`, `sandbox_spawn/`, `exec_remote/`, `local_secret/`, `output_store/`, `late_result_bus/` and broker provisioning in `gh_shim_worker_broker.rs`. `secret_proxy/` re-exports the proxy from `aft-net` and adds the git adapter |

## `packages/`

```text
aft-bridge/        Shared by all harnesses: transports (standalone pool, subc), binary resolution and download, ONNX runtime, logging, formatting helpers
aft-cli/           `npx @cortexkit/aft`: setup, doctor, index, LSP and filter management, harness adapters
opencode-plugin/   @cortexkit/aft-opencode: V1 plugin and V2 runtime (`src/entry/`), tools, wakes, permissions, TUI
pi-plugin/         @cortexkit/aft-pi: Pi and OMP plugin, tools, commands, dialogs
npm/               One npm package per platform carrying the prebuilt `aft` binary
```

TypeScript packages keep their tests under `packages/*/src/__tests__/`.

## Naming

Rust command handlers are snake_case files in `crates/aft-tools/src/commands/`;
Rust tests use the *_test.rs* or *_tests.rs* suffix or live in `crates/aft/tests/`.
TypeScript tool groups are short capability nouns in `packages/*/src/tools/`;
tests use the `.test.ts` suffix.

## Where to add new code

- **Agent tool, argument mapping:** `crates/aft-tools/src/subc_translate.rs`.
- **Agent tool, rendered text:** `crates/aft-tools/src/subc_format.rs`.
- **Agent tool, OpenCode adapter:** add it under `packages/opencode-plugin/src/tools/` and register it in `packages/opencode-plugin/src/tool-registration.ts`. Hoisted host-slot tools go in `packages/opencode-plugin/src/tools/hoisted.ts`.
- **Agent tool, Pi adapter:** add it under `packages/pi-plugin/src/tools/` and register it in `packages/pi-plugin/src/tool-registration.ts`.
- **Agent tool argument added, removed or renamed:** regenerate `crates/aft-subc/src/subc_tool_schemas.json` with `bun run --cwd packages/opencode-plugin build:tool-schemas`.
- **Runner catalog (presets, per-tool tags, capabilities):** `crates/aft-subc/src/subc/tool_provider.rs`; the catalog goldens regenerate with `cargo test -p aft-subc --lib regenerate_tool_provider_catalog -- --ignored`.
- **Rust command handler:** add it under `crates/aft-tools/src/commands/`, export it from `crates/aft-tools/src/commands/mod.rs`, and add it to the dispatch in `crates/aft/src/dispatch.rs`.
- **Management operation (no agent tool):** follow the example in `crates/aft-tools/src/commands/health_digest.rs`.
- **Shared runtime logic:** put area behavior in the area crate, context coordination in `crates/aft-engine/src/`, and shared primitives in `crates/aft-base/src/`, outside command handlers.
- **Import language:** implement `ImportSyntax` in `crates/aft-parse/src/imports/` and register it in `crates/aft-parse/src/imports/mod.rs` (`syntax_for`).
- **Bash output compressor:** implement `Compressor` under `crates/aft-compress/src/compress/` and add it to `compressors_in_dispatch_order()` in `crates/aft-compress/src/compress/mod.rs`. Add declarative TOML filters under `crates/aft-compress/src/compress/builtin_filters/` and list them in `crates/aft-compress/src/compress/builtin_filters.rs`.
- **Bash rewrite rule:** `crates/aft-shell/src/bash_rewrite/rules.rs` (implements `RewriteRule`), with its decision class in `crates/aft-shell/src/bash_rewrite/catalog.rs`; context dispatch lives in `crates/aft-engine/src/bash_rewrite/dispatch.rs`.
- **Inspect scanner:** add it under `crates/aft-inspect/src/inspect/scanners/` and register it in `crates/aft-inspect/src/inspect/scanners/mod.rs`.
- **LSP behavior:** `crates/aft-inspect/src/lsp/`.
- **Language server installer (supported servers, versions, verification):** `crates/aft-lsp-install/src/`; scheduling and publication in `crates/aft-engine/src/lsp_install/`.
- **Patch parsing or matching:** `crates/aft-edit/src/patch/`.
- **Hashline apply or repair rule:** `crates/aft-edit/src/hashline/apply/`. Reference input/output fixtures live in `crates/aft-edit/src/hashline/oracle/`.
- **Sandbox rules:** `crates/aft-db/src/sandbox_profile.rs` (profile), `crates/aft-shell/src/sandbox_spawn.rs` (spawn policy), `crates/aft-shell/src/sandbox_spawn/native_profile.rs` (translation to the `cortexkit-sandbox` crate's backends), `crates/aft-tools/src/cli/sandbox_launch/` (launcher: `native.rs` for macOS and Linux hooks, `linux_host.rs`, Windows).
- **Access policy and grants:** `crates/aft-db/src/access_policy.rs`; per-call route policy in `crates/aft-subc/src/subc/call_policy.rs`; remote folder grants and consent in `crates/aft-subc/src/subc/remote_consent.rs` and `crates/aft-db/src/db/remote_grant_rows.rs`.
- **Session trust for a new runner or reserved module:** the exact (module, harness) pair in `HARNESS_SCOPED_FIRST_PARTY_MODULES` (`crates/aft-subc/src/subc/route_trust.rs`).
- **Agent child environment, git hooks:** `crates/aft-shell/src/agent_child_env.rs`.
- **`gh` shim routing:** `crates/aft-github/src/gh_shim.rs`. GitHub read rendering: `crates/aft-github/src/github_read/`.
- **Alerts:** `crates/aft-base/src/alert_records.rs` (SQLite records); accepted diagnostic snapshots in `crates/aft-inspect/src/alert_state.rs`.
- **List truncation surface:** add it under `crates/aft-index/src/list_surfaces/` and register it in `crates/aft-index/src/list_surfaces.rs`. The one for bash output is `crates/aft-compress/src/bash_list_surface.rs`.
- **Search query classification:** `crates/aft-index/src/query_shape.rs`.
- **Semantic embedding backend:** `crates/aft-index/src/semantic_index.rs`, `crates/aft-index/src/synapse_embed.rs`, and the backend config in `crates/aft-base/src/config.rs`.
- **ONNX Runtime library pinning:** `crates/aft-index/src/ort_pin.rs`.
- **Index store format (a section, record or lifecycle rule):** `crates/aft-store/src/`. How AFT builds, refreshes or reads it: `crates/aft-index/src/data_layer/` and `crates/aft-inspect/src/inspect/data_sources.rs`; command read adapters: `crates/aft-tools/src/commands/data_callgraph.rs` and `crates/aft-tools/src/commands/data_search.rs`.
- **Document text format or reader:** `crates/aft-documents/src/` (`text.rs`, `readers/`). The pipe protocol and reader lifecycle are in `process/`; the shared document cache is in `cache.rs`.
- **Call-graph resolution rule:** `crates/aft-parse/src/callgraph_store/` (dispatch, bindings, facts); bump `EXTRACTOR_VERSION` in `crates/aft-index/src/data_layer/content.rs` when stored records change.
- **Downloaded grammar:** `crates/aft-parse/src/grammar/` (manifest, download, runtime); language selection in `crates/aft-parse/src/parser/grammar_selection.rs`, index integration in `crates/aft-index/src/data_layer/grammar.rs`. Grammar identity also participates in record keys in `crates/aft-index/src/data_layer/content.rs`.
- **Standing root keys:** `crates/aft-db/src/scoped_key.rs` and `crates/aft-db/src/db/standing_roots.rs`.
- **Windows path normalization:** `crates/aft-base/src/windows_path.rs`.
- **Bridge export:** add the module under `packages/aft-bridge/src/` and re-export it from `packages/aft-bridge/src/index.ts`.
- **CLI command:** add it under `packages/aft-cli/src/commands/` and dispatch it from `packages/aft-cli/src/index.ts`.
- **Platform binary package:** add a directory under `packages/npm/`.
- **Rust integration test:** `crates/aft/tests/integration/`.
- **Benchmark:** add a directory under `benchmarks/`.

# Architecture

A short map of how AFT is put together. Directory layout and "where does new
code go" live in [STRUCTURE.md](STRUCTURE.md); the agent-facing tool contract
lives in [docs/tools.md](docs/tools.md).

## What AFT is

AFT is a Rust tool (`agent-file-tools`, binary `aft`) that gives coding agents
structure-aware reading, editing, search, navigation, inspection, and bash.
Agents reach it in three ways:

- **Harness plugins.** `packages/opencode-plugin` (OpenCode V1 and the OpenCode V2
  runtime in `packages/opencode-plugin/src/entry/server-runtime.mjs`) and
  `packages/pi-plugin` (Pi and the Pi-compatible OMP host). Both share
  `packages/aft-bridge`, which resolves or downloads the binary and owns the
  transport.
- **Session runners.** A runner that hosts sessions without an AFT plugin
  (Broca for delegated workers; CortexKit's harness modules for OpenCode 2,
  Claude Code, Antigravity and Pi sessions) fetches AFT's tool catalog and calls tools over
  the tool-provider role. AFT names these sessions harness `runner`
  (`opencode2`, `claude-code`, `antigravity`, and `broca` parse to it).
- **MCP facades.** Clients outside the fleet bind as `mcp:<client>` and are
  untrusted (see Config and trust).

`packages/aft-cli` is the `npx @cortexkit/aft` CLI (setup, doctor, LSP and
filter management).

The `aft` binary runs in one of two modes. **Standalone**: the bridge spawns `aft`
per project root and speaks NDJSON over stdin/stdout. **Subc** (the normal
case): `aft --subc <connection-file>` connects to the Subconscious daemon over
loopback TCP, authenticates, and serves tool calls on per-session routes; the
bridge then talks to the daemon instead of a child process. The plugins use
subc when the user-tier `subc.connection_file` is set; a configured but
missing connection file fails loudly rather than falling back to standalone.

## Rust crate boundary

`aft-engine` (`crates/aft-engine/src/`) composes the project runtime. Its
`AppContext` binds the area implementations to each project's configuration and
lifecycle. The engine owns the ENGRAM backup catalog (`engram_catalog`) and keeps
the re-exports and adapters that preserve existing `aft_engine::` paths. It does
not depend on `aft-tools`, `aft-subc`, or `agent-file-tools`.

Below the engine, six area crates own the implementations:

| Area crate | Owns | Allowed dependencies on other areas |
|---|---|---|
| `aft-edit` | File edits, formatting, patches, hashline, backups and checkpoints | None |
| `aft-index` | Search and query classification (`query_shape`), index maintenance, embeddings and ONNX Runtime pinning (`ort_pin`), the list-envelope surface registry and file watchers | `aft-edit` |
| `aft-inspect` | Inspection, language servers and alert state | `aft-index`, `aft-edit` |
| `aft-lsp-install` | Managed language server installation and cache verification | None |
| `aft-github` | GitHub reads, the `gh` shim, worker-jail canary (`worker_jail_canary`) and the worker broker client and protocol | `aft-edit` |
| `aft-shell` | Shell execution, sandbox spawning, task tracking and worker broker provisioning | `aft-github`, `aft-edit`; its tests also use `aft-inspect` and `aft-index` |

Areas can use shared foundation, database, parsing and index-format code from
`aft-base`, `aft-compress`, `aft-db`, `aft-documents`, `aft-net`, `aft-parse` and `aft-store`, and the standalone
`aft-tokenizer` and `aft-secret-rules` libraries. `aft-compress` sits above
`aft-base` and below the area crates, and owns bash output compression,
the filter registry and the list envelope of bash output
(`bash_list_surface`). `aft-net` also sits below the area crates, above `aft-base`;
it owns URL fetching, secret consent, the secret proxy and local-secret policy.
`aft-base` owns process-group supervision (`process`), which the shell and
language servers share.

`aft-shell` compiles beside `aft-index` and `aft-inspect`, so its library must
not depend on either; it reaches the file watcher through an interface that the
engine implements. Areas do not import
`AppContext`; the engine supplies the narrow interfaces they need. The
[engine boundary table](crates/aft-engine/BOUNDARY.md) records the owners and
reasons for these interfaces, compatibility paths and other cross-crate items.

The three packages above the engine are:

- **`aft-tools`** (`crates/aft-tools/src/`, library `aft_tools`) owns the native
  CLI, command handlers, and tool-call pipeline shared by both modes. Its
  index adapter exposes the measurement runner next to the pipeline it calls.
- **`aft-subc`** (`crates/aft-subc/`, library `aft_subc`) owns the `subc` module:
  daemon connections, routing, and the tool catalog. It calls the shared
  pipeline in `aft-tools`; `aft-tools` does not depend on `aft-subc`. See the
  [daemon and tools boundary](crates/aft-tools/BOUNDARY.md) for the interfaces
  that cross between them.
- **`agent-file-tools`** (`crates/aft/`, library `aft`) is the facade. It keeps
  the `aft` binary, installs callbacks at startup, and hosts the auxiliary
  binaries, examples, and integration test targets. It re-exports tools,
  daemon, and lower-crate modules at their existing `aft::` paths, including
  `aft::data_layer::trace_measure::run`. The install command remains
  `cargo install agent-file-tools`.

Unit tests live with the code they exercise; tests of composed area behavior
live in `aft-engine`. Tests that need daemon state live in `aft-subc` or the
facade's integration targets. Daemon tests that need handler fixtures use
`aft-tools/test-support`, and upper-layer tests can reach engine fixtures
through `aft_engine::test_bridge` with `aft-engine/test-support`.

## Subsystems

**Tool-call pipeline.** A tool call is a `tool_call` request in standalone mode
or a route call in subc mode. Both use the pipeline in `aft-tools`: map
arguments and path aliases to a native command, run the handler, format the
result on the server, and append alerts and the status bar. List results use
the truncation envelope in `crates/aft-base/src/list_envelope.rs`, whose
trailer reads `shown N of M <unit> (<reason>) · narrow: <knobs>`.

**Tool-provider role.** `crates/aft-subc/src/subc/tool_provider.rs` serves
`role.describe`, `tool.catalog`, `tool.views`, `tool.call`, `tool.withdraw`,
and `late_results`. The preset (`head`, `worker`, `reader`) selects the tools;
when the runner names the model, GPT gets `apply_patch` and other models get
`edit` and `write`. The worker's catalog fetch freezes remote execution and
sibling checkout settings for that bind identity and scope. The call ledger
makes keyed replies available as late results after a restart. Long calls
send keepalives; background completions go only to the launching caller.

**Remote calls.** Callosum routes federated calls to project-free `RemoteTools`
routes; a `fed:` harness alone does not make a local route remote. Admission
resolves the portable project key through Entorhinal, requires a non-federated
bind to the canonical folder, validates `schema_pin`, and consults Cingulate
for per-caller folder consent. The daemon edge audits calls and uses the call
ledger for keyed calls. File tools run in confined single-request sessions;
`aft-shell` runs remote shell commands in a Linux sandbox, in the foreground
and without local task IDs.

**Scopes and runs.** The daemon stamps each route as a head, worker, flow, or
code-mode run, choosing its catalog, saved grants, and process ownership. AFT
kills a scope's shells only when `scope.describe` confirms the scope ended. Code
mode runs with the access of the head or worker it serves, and its background
commands belong to that agent. Flows get read-only operations on call-scoped
routes, not general tools.

**Access policy.** `AppContext`'s write and read path validators apply the
policy from `crates/aft-db/src/access_policy.rs`. The daemon edge installs the
call's ask route and saved-grant scope and enforces the root restrictions for
untrusted binds and confined workers. Workers ask Cingulate through the daemon,
and approved grants can be saved in `aft.db`. Plugin heads use the host's
permission prompt instead.

**Executor.** `crates/aft-base/src/executor/` schedules jobs per project root.
The `Mutating` lane is a writer barrier; a route bind starts with a shared
hold and takes the barrier only if it must change the root. Maintenance uses
a bounded queue, coalesces repeat drains, and cannot starve tool calls. Long
jobs check a cancellation token at phase boundaries, and heavy builds share
process-wide slots.

**Index store.** Text, call-graph, and meaning indexes are on by default.
`aft-store` owns their immutable segments and publication manifests. Worktrees
and clones with the same root commits share segments but keep separate checkout
state; leases protect generations in use. `crates/aft-index/src/data_layer/`
builds, refreshes, and queries that state, reusing a close sibling checkout when
possible. Text publishes first and updates on edits; `grep` and `glob` walk
the folder until it is ready. The call graph refreshes when a checkout is bound
or built, after two quiet minutes (except on roots only workers bind), or on
demand; readers wait up to 30 seconds and report building rather than serving
an old graph. `aft_search` blends lexical and meaning results, with embeddings
from fastembed, an OpenAI-compatible endpoint, Ollama, or Synapse.
Parent-folder sessions query child checkouts; standing roots are indexed
independently of sessions.

**Documents.** `read`, `outline` and `zoom` work on the extracted text of Word,
Excel, PowerPoint, EPUB, email and PDF files. `grep` and `search` look into a
document that is named or matched by `include`, and into all documents in
folders confirmed to be outside a Git repository. `edit`, `write` and `patch`
change Word and Excel files through that text, and the reader process proves
each change before AFT writes it. On a Mac, a second confined process reads
scanned PDF pages. `aft-documents` owns text and source locations; AFT
passes opened, hashed bytes to a separate, bounded reader process. Compressed
text is cached by content, format and reader version outside the project index
families. A per-checkout list (`crates/aft-index/src/document_list/`) lets
`grep` skip documents that cannot match; it never grants read access.

**Edit, patch, and hashline.** `aft-edit` provides the shared snapshot, mutate,
diff, and validate path for writes, edits, and refactors, and runs configured
formatters and checkers. Text writers refuse files that aren't UTF-8 text or a
document that AFT can change. `apply_patch` rejects invalid patches before
execution. Replacements are atomic per file, not across a patch: successful
changes are kept if another hunk fails, with snapshots available to undo them.
In hashline mode, `read` tags lines and `edit` applies one patch addressed by
those tags as a two-phase transaction.

**Bash.** `aft-shell` owns rewrite rules, permission scans, spawn policy, and
foreground, background, and PTY execution. The engine dispatches accepted
rewrites to AFT tools without falling back to native bash. `pkill`, `killall`
and `kill` forms that provably hit unrelated programs are refused. The native
launcher enforces the sandbox with Seatbelt on macOS. On Linux it uses
bubblewrap, layering Landlock in `strict` mode and falling back to Landlock
alone when bubblewrap or user namespaces are unavailable. On Windows the
`aft-mxc-launch` program runs commands in an MXC sandbox, without PTY support.
A required sandbox that cannot be enforced fails closed. Head agents and
workers in subc mode can pass `escape_sandbox` to ask, through Cingulate, to
run one command outside it (`crates/aft-subc/src/subc/sandbox_escape.rs`). On
macOS and Linux, a local head's command that names a listed program can also
ask to run only that program outside, through shims on `PATH`
(`local_secret/program_door/`; program table in
`crates/aft-db/src/asked_programs/`). The child environment strips daemon
credentials and puts the `gh` shim and managed git hooks on `PATH`. Foreground
commands that outlast their wait window become background tasks. Finished
output is compressed, using project filters only for trusted projects; running
output is not. Replies and completion previews mask credentials; saved output
files stay unmasked.

**Remote execution.** With user-tier `remote_exec.enabled`, `aft-shell` sends
bash calls with `runon` to the daemon's `exec-remote/v1` capability. The job gets
a copy of the checkout; only output, exit status, and files in `return_paths`
come back. AFT refuses commands that would edit tracked files before submitting
them.

**Local secrets.** With user-tier `secrets.local.enabled` (off by default), a
local command can use SSH keys, git credentials or a sudo password without
seeing them. Each use needs a daemon approval or saved rule. `aft-shell` holds
the material (per-call ssh agent, git proxy route, direct sudo outside the
sandbox) and masks output. Remote and PTY commands are ineligible, and the
bash `sudo` argument needs a foreground command. Separately, on macOS and Linux
a command of the form `<program> <args> <<< '{{ck-secret:label}}'` can, once
approved, hand that program a vault password on stdin.

**Inspect.** `crates/aft-inspect/src/inspect/` reports diagnostics, metrics,
and TODOs, plus cross-file results such as dead code, unused exports, duplicates,
and cycles. JS/TS liveness uses Oxc. Cross-file results are cached per file and
computed on demand; the background scheduler refreshes only the status bar's
TODO count. Each call waits for current analysis and returns `FRESH`, `PARTIAL`
with named gaps, `INTERRUPTED`, or `PHASE-FAILED`. `scope` narrows reporting and
diagnostic collection, not which files the cross-file analysis considers.

**LSP.** `crates/aft-inspect/src/lsp/` discovers and runs language servers per
workspace root, handles JSON-RPC and document sync, and stores diagnostics.
Servers start when needed and shut down after the idle TTL. Plugins can install
missing servers.

**Config and trust.** AFT reads user and project JSONC, each with optional
harness overrides. In subc mode it reads the project file itself and gets
approved user settings through `config.gate`. It reads the user file itself
only without the gate, or when settings approval is off and the service refuses
the file or leaves out a part of it.
`crates/aft-base/src/config_resolve.rs` merges the two tiers: project values may
tighten security settings but not weaken them. The daemon edge grants
first-party binds full replies; reserved modules qualify only for checked
module and harness pairs. Untrusted binds get text-only replies, forced
project-root restriction, no bash-state observation, and bash only after a host
grant. See [docs/config.md](docs/config.md).

**`gh` shim and GitHub reads.** `aft-github` owns the shim that the binary runs
as `gh` or `aft gh-shim`. The list of commands for bots is built into AFT, and
Service Connections says which bot owns a repository. Reads pass through to the
real `gh`. A write whose owner can't be established is refused with exit 86; it
never runs under the person's login instead. Bot writes use a per-command relay
ticket bound to the launching session, not daemon credentials in the child. With
`github.read`, the read and navigation tools fetch issues and pull requests,
number discussion entries, and disclose when they fall back to the last good
SQLite render. See [docs/gh-shim.md](docs/gh-shim.md).

**Apps: display records and page bundles.** The daemon edge keeps display
records, checks app reads against the caller's session and scope, and serves
view templates keyed by the exact tool definition used. The engine's
`crates/aft-engine/src/page_collect/` reads HTML and its referenced files into a
private snapshot under the agent's read policy.

**Backups and checkpoints.** `aft-edit` records bounded undo snapshots per
session and path; `aft_safety undo` pops them. Named checkpoints are scoped to
the session, with count and retention limits. For a managed head chat, both
belong to its agent rather than the chat (`backup/namespace.rs`).

**Health and alerts.** `aft-inspect` ingests authoritative LSP diagnostics.
`aft-tools` tracks what is new per session and root, appends reminders and the
status bar to tool results, and warns about repeat calls. The management
operation `health.digest` returns current counts with freshness evidence. The
subc health report exposes readiness, memory, and anything keeping an idle
root from being reclaimed.

**Lifecycle and storage.** Configure binds a root, resolves its config,
starts the platform watcher in `aft-index`, and schedules index warmup after
acknowledging the bind. AFT never indexes the home folder or filesystem roots.
When the last route leaves, maintenance is cancelled and builders retire;
warm artifacts remain until `idle.root_ttl_minutes` expires. SQLite state lives
in `aft.db` under `~/.local/share/cortexkit/aft/` by default; set
`AFT_STORAGE_DIR` to use a different directory.
The provider keeps a recovery journal beside `aft.db`, outside database
backups. Before it opens the restored database to callers, it reapplies
permission revocations and one-time approval claims and recovers lost call admissions.

## Code map

Crate and package homes are in [STRUCTURE.md](STRUCTURE.md).

| Subsystem | Where |
|---|---|
| Bridge, transports, binary resolution | `packages/aft-bridge/src/` (`transport-factory.ts`, `pool.ts`, `bridge.ts`, `subc-transport.ts`, `resolver.ts`) |
| Process entry, standalone loop | `crates/aft/src/` (`main.rs`, `startup.rs`, `dispatch.rs`, `pipe/`), `crates/aft-base/src/protocol.rs` |
| Subc edge (binds, trust, push, drain) | `crates/aft-subc/src/subc/` |
| Tool-call pipeline | `crates/aft-tools/src/` (`run_tool_call.rs`, `subc_translate.rs`, `subc_format.rs`, `response_finalize.rs`, `bounded_io_command.rs`, `tool_output.rs`, `commands/tool_call.rs`), `crates/aft-index/src/list_surfaces/` |
| Tool-provider role | `crates/aft-subc/src/subc/` (`tool_provider.rs`, `remote_policy.rs`, `keepalive.rs`), `crates/aft-db/src/db/call_ledger.rs`, `crates/aft-db/src/db/catalog_edit_modes.rs` |
| Remote calls (federated) | `crates/aft-subc/src/subc/` (`remote_calls.rs`, `remote_call_service.rs`, `remote_consent.rs`, `remote_bash.rs`), `crates/aft-edit/src/agent_data/transport.rs` (project registry), `crates/aft-shell/src/sandbox_spawn/remote.rs`, `crates/aft-db/src/db/` (`remote_grant_rows.rs`, `remote_audit_rows.rs`) |
| Scopes, runs, code mode | `crates/aft-subc/src/subc/` (`scope_describe.rs`, `run_scope.rs`, `codemode.rs`, `flow_read.rs`) |
| Access policy, consent, grants | `crates/aft-db/src/` (`access_policy.rs`, `db/access_grants.rs`), `crates/aft-subc/src/subc/` (`call_policy.rs`, `consent.rs`, `access_grants.rs`) |
| Executor | `crates/aft-base/src/executor/`, `crates/aft-base/src/cold_build_limiter.rs` |
| Runtime state | `crates/aft-engine/src/context.rs` (`AppContext`) |
| Index store in AFT | `crates/aft-index/src/data_layer/`, `crates/aft-inspect/src/inspect/data_sources.rs`, `crates/aft-tools/src/` (`data_layer.rs`, `trace_measure_run.rs`, `commands/data_callgraph.rs`, `commands/data_search.rs`) |
| Text search | `crates/aft-index/src/grep_executor.rs`, `crates/aft-index/src/data_layer/text_scope.rs` |
| Semantic search | `crates/aft-tools/src/commands/semantic_search/`; `crates/aft-index/src/` (`search_b2/`, `search_state/`, `synapse_embed.rs`, `semantic_index.rs`, `data_layer/vectors.rs`) |
| Call graph | `crates/aft-parse/src/callgraph_store/` (resolver), `crates/aft-index/src/data_layer/callgraph.rs`, `crates/aft-tools/src/commands/data_callgraph.rs`, `crates/aft-parse/src/callgraph.rs`, `crates/aft-index/src/calls.rs` |
| Parent-folder sessions | `crates/aft-tools/src/commands/parent_query/`, `crates/aft-engine/src/parent_search/`, `crates/aft-index/src/data_layer/` (`parent_session.rs`, `parent_query.rs`, `parent.rs`) |
| Standing roots | `crates/aft-db/src/` (`standing_roots.rs`, `scoped_key.rs`, `db/standing_roots.rs`), `crates/aft-subc/src/subc/standing.rs` |
| Parsing and symbols | `crates/aft-parse/src/` (`parser.rs`, `grammar/`, `imports/`), `crates/aft-base/src/` (`symbols.rs`, `language.rs`) |
| Edit, patch, hashline | `crates/aft-edit/src/` (`edit.rs`, `format.rs`, `patch/`, `hashline/`), `crates/aft-parse/src/fuzzy_match.rs` |
| Bash | `crates/aft-shell/src/` (`bash_rewrite/`, `bash_permissions/`, `bash_background/`, `bash_db_hints/`, `sandbox_spawn.rs`, `agent_child_env.rs`), `crates/aft-engine/src/bash_rewrite/` (context wiring), `crates/aft-db/src/sandbox_profile.rs`, `crates/aft-tools/src/cli/sandbox_launch/`, `crates/aft-base/src/pty_render.rs` |
| Remote execution, secrets | `crates/aft-shell/src/` (`exec_remote/`, `bash_background/remote.rs`), `crates/aft-net/src/` (`secret/`, `secret_proxy/`), `crates/aft-subc/src/subc/secret_consent.rs` |
| Local secrets | `local_secret/` under `crates/aft-shell/src/`, `crates/aft-net/src/`, `crates/aft-subc/src/` and `crates/aft-db/src/` |
| Process-group supervision | `crates/aft-base/src/process.rs`, `crates/aft-base/src/process/macos_ancestry.rs` |
| LSP installation | `crates/aft-lsp-install/src/`, `crates/aft-engine/src/lsp_install/` (coordinator), `crates/aft-base/src/lsp_install_state.rs` (shared state) |
| Config | `crates/aft-base/src/` (`config.rs`, `config_resolve.rs`, `feature_config.rs`, `config_fix.rs`, `subc_config.rs`), `crates/aft-engine/src/config_live/` (reloads) |
| GitHub | `crates/aft-github/src/` (`gh_shim.rs`, `gh_shim_relay/`, `gh_shim_speech/`, `github_read/`, `gh_shim_worker_broker.rs`, `worker_jail_canary.rs`), `crates/aft-shell/src/gh_shim_worker_broker.rs` (provisioning), `crates/aft-db/src/db/github_read_cache.rs` |
| Apps: display records, page bundles | `crates/aft-subc/src/subc/` (`rich_ui/`, `tool_views.rs`), `crates/aft-engine/src/page_collect/`, `crates/aft-db/src/db/rich_ui.rs` |
| Backups, checkpoints | `crates/aft-edit/src/` (`backup.rs`, `checkpoint.rs`, `agent_data/`), `crates/aft-db/src/db/backups.rs` |
| Health, alerts | `crates/aft-engine/src/status_snapshot.rs`, `crates/aft-inspect/src/alert_state.rs`, `crates/aft-tools/src/` (`response_finalize.rs`, `commands/health_digest.rs`), `crates/aft-subc/src/subc/health.rs`, `crates/aft-base/src/` (`alert_records.rs`, `memory.rs`) |
| Watcher | `crates/aft-index/src/` (`watcher_backend/`, `watcher_filter.rs`, `watcher_filter/`), `crates/aft-engine/src/context/watcher_changes.rs` (context wiring) |

## Honest Reporting Convention

Every response lets the agent tell three states apart:

1. **Could not do the work**: `success: false` with a machine-readable `code`
   and a `message`.
2. **Did the work, complete**: `success: true` and, where results can be
   partial, `complete: true`, meaning an absent item really is absent.
3. **Did the work, partial**: `success: true`, `complete: false`, and a named
   gap (`pending_files`, `unchecked_files`, `skipped_files: [{file, reason}]`,
   `scope_warnings`, ...). A scope that matched nothing says
   `no_files_matched_scope: true` rather than returning an empty success.
   Skipped side steps use a specific `<step>_skipped_reason`.

The canonical field list is the `Response` doc comment in
`crates/aft-base/src/protocol.rs`.

## Rules that bite

- **Report honestly.** Never return an empty success for work that was not
  done; name the gap. Silent partial results are the bug this codebase guards
  against most.
- **Path restriction.** File access goes through `AppContext::validate_path`
  (mutations) or `validate_read_path` (reads, which may also open a session's
  own bash output files). Restriction is on with `restrict_to_project_root`
  and always forced for untrusted binds; symlinks are resolved so they cannot
  escape the root.
- **Check a Windows network path by its text first.** Opening or resolving one
  signs in to the server (`crates/aft-base/src/network_share.rs`).
- **Don't download cloud files.** Opening a macOS or Windows cloud placeholder
  fetches it. Search, indexing and inspection check
  `aft_base::cloud_files` before reading content, and searches disclose what
  they skipped.
- **Guard broad walks on macOS.** Walk trees with `GuardedWalkBuilder`
  (`crates/aft-base/src/project_walk/guarded.rs`), which skips protected folders
  such as Documents unless the search starts inside them.
- **Internet connections use `aft_base::outbound_proxy`.** A failed proxy never
  falls back to a direct attempt.
- **Never open a second file descriptor on a live SQLite file set.** Closing
  any descriptor to a file releases every POSIX advisory lock the process holds
  on it, so another process can reset the shared-memory file under a live
  mapping and crash the daemon. Go through the owning connection and SQLite's
  own APIs. Never read `-wal` or `-shm` directly, and never copy a database
  that is still open.
- **Apply bounds at the iterator.** A cap or deadline must stop the walk or
  query that produces items, not trim a fully collected list afterwards.
- **A root with no bound route does no indexing.** Unbound roots run no
  indexing or maintenance; late async work must not reactivate them.
  Configured standing roots are the only exception, and the standing actor
  owns them.
- **Every subc request gets a terminal frame.** The daemon holds a request's
  credit until the module sends `Response`, `Error`, or `StreamEnd` for it. Any
  path that stops tracking a request (cancel, root reclaim, drain) must send
  that frame itself (`crates/aft-subc/src/subc/drain.rs`).
- **Kill only on a confirmed scope end.** A closed route, a drain or a module
  restart is not a scope end; only the daemon's `scope.describe` answer is.
- **Test doubles are no more capable than the real thing.** A fake that
  succeeds where the real transport, filesystem, or server would fail proves
  nothing about production.

## Further reading

[CLIs](docs/cli.md) · [hashline grammar](docs/hashline.md) ·
[`health.digest`](docs/health-digest.md) ·
[health freshness](docs/health-freshness.md) ·
[memory attribution](docs/memory-census.md) ·
[subc readiness and warmup](docs/design/subc-readiness-warmup.md) ·
[OpenCode V2 plugin](docs/design/opencode-v2-plugin-playbook.md) ·
[watcher backends](docs/investigations/watcher-backends-reference.md) ·
[benchmarks](docs/benchmarks.md)

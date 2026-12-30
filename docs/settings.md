# AFT settings

Full descriptions of AFT's settings. The Settings page shows a one-sentence summary of each setting; this page keeps the complete text under a heading named by the setting's key path.

## memory

Machine-local resource profile, user config base only. lean uses less memory and can build more slowly: it uses a smaller shared block cache, four call-graph resolver threads on Linux and macOS, and immediate freed-memory return on Linux. Windows keeps all CPUs. balanced keeps the previous limits. When unset, total physical RAM selects lean below 8 GiB, otherwise balanced; unreadable RAM selects balanced. Changes apply to subsequent builds and shared block cache sizing without a restart. Other limits and meaning-search settings stay unchanged.

## durability

Process-wide file flush policy from the user config base only. Project values and all harness overrides have no effect.

## durability.macos_full_sync

On macOS, restore F_FULLFSYNC drive-cache flushes instead of faster plain fsync. Plain fsync can lose recent writes on power loss, but adds no loss on daemon kill or OS crash. Applies to AFT files and directories, not SQLite; ignored on Linux and Windows. Takes effect on the next sync.

## storage

Storage-wide settings from the user config base only. Project values and every harness override are ignored.

## storage.cache_dir

Existing absolute cache parent (~ is expanded); AFT creates only its marked aft/ namespace. A path through symlinks is resolved once when first used and pinned by device and inode; if it later names a different directory, or is missing, unwritable or identity-changed, all disk caches turn off with cache_dir_unavailable and never fall back to storage. Rechecked on binds and at most once a minute. First enrollment requires a different device from durable storage; cache_dir_on_storage_device refuses main-disk mount stubs on every platform. Once a storage root has used a cache directory, removing this key keeps caches off; set it to null to move caches back to the storage root. Only the user config base may set this; harness/project overrides are dropped. Old caches are not migrated; doctor --fix reclaims only identity- and ownership-verified inactive cache domains. Choose default for the same behavior as omitting the setting; choose main_disk to return caches to the storage root (the old null spelling); choose dir with path to use a cache parent.

## edit_mode

Select the edit/read surface. Hashline mode renders tagged reads and changes edit arguments to exactly { patch }. Applies to sessions that start after the change.

## format_on_edit

Auto-format files after edits with the language's configured formatter. Default false: formatting can reflow the file under the agent and stale the next edit's context.

## revision_reads

Let read, aft_outline and aft_zoom take a `ref` argument that reads a file as it is at a git revision (branch, tag, SHA, or forms like HEAD~2) from the repository's object store, without touching the working tree. Default false: the argument is not offered and a call that passes it is refused.

## formatter_timeout_secs

Maximum seconds an external formatter is allowed to run before AFT kills it and reports `format_skipped_reason: "timeout"`. Raise for slow formatters in large projects.

## type_checker_timeout_secs

Maximum time in seconds for an external type checker to run. The default is 30 seconds.

## formatter

Per-language formatter overrides keyed by language (e.g. 'typescript', 'python', 'rust', 'go'). nixfmt is valid only under the 'nix' key.

## checker

Per-language type checker overrides keyed by language (e.g. 'typescript', 'python', 'rust', 'go').

## configure_warnings_delivery

How missing formatter/checker/LSP binary warnings are shown after configure. 'toast' (default) uses a 10s TUI or HTTP toast without adding session chat messages. 'log' writes to the plugin log only. 'chat' uses legacy ignored user messages in the session transcript. Warnings for formatters/checkers are only emitted when format_on_edit is true or a per-language formatter is set; checker warnings require validate_on_edit 'syntax' or 'full' or an explicit checker. There is no top-level 'formatters' key — use format_on_edit, formatter, and checker instead.

## disabled_tools

Tool names that are not registered; every other AFT tool is registered. When absent from the user config it defaults to ["aft_move", "aft_delete"]; an explicit list (including []) replaces that default. Host tool names ('read', 'grep', 'bash', ...) leave the host's own tool in place. Project config may only add names and cannot disable aft_safety or a host tool slot.

## file_access

**File access.** Settings for how AFT tools access files and folders.

## file_access.outside_project

**Access outside the project.** The default, `ask_to_change`, lets a Fonso's file tools read outside the project and asks before a change. With `ask`, it asks before reading too. In AFT 1.0, `ask_to_change` also lets your own OpenCode or Pi chat read outside the project through CortexKit, subject to your OpenCode permission rules. Standalone AFT and the old plugins still follow their host's `ask` rules for `ask_to_change`. An existing grant can still permit access, and other safety checks still apply.

## indexes

Background indexes. Each defaults on and builds independently of which tools are registered. Project config can only turn an index off.

## indexes.trigram

Trigram index for indexed grep/glob and the lexical aft_search lane. With false, no text index is built, and grep and glob walk the folder.

## indexes.semantic

Semantic (embedding) index for the semantic aft_search lane. The default local backend may download an ONNX runtime and model and use CPU.

## index

Configure indexes for folders even when no session is open in them. By default, no folders are configured for standing indexing.

## index.roots

List the folders to index, with a path and a list of indexes to build for each folder. The default is an empty list.

## inspect

Codebase health inspection config. Enabled by default; set inspect.enabled=false to hide aft_inspect.

## inspect.enabled

Runtime switch for aft_inspect. Defaults to true. When false the registered tool reports inspect_disabled; use disabled_tools to unregister it.

## inspect.diagnostics_timeout_ms

Blocking LSP diagnostics deadline in milliseconds. Values are clamped to 10000..600000. User config sets the baseline; project config may only raise the effective deadline so a repository cannot silently reduce diagnostic completeness for another consumer.

## inspect.tier2_pass_timeout_ms

Hard deadline for one Tier-2 pass, including projection and scanning. On expiry AFT cooperatively cancels the pass and releases its cold-build slot.

## inspect.categories

Per-category computation switches, all true by default. Off categories run no scans or refreshes and render as off, never incomplete. Project config may only turn a category off.

## inspect.categories.diagnostics

Per-category computation switches, all true by default. Off categories run no scans or refreshes and render as off, never incomplete. Project config may only turn a category off.

## inspect.categories.todos

Per-category computation switches, all true by default. Off categories run no scans or refreshes and render as off, never incomplete. Project config may only turn a category off.

## inspect.categories.dead_code

Per-category computation switches, all true by default. Off categories run no scans or refreshes and render as off, never incomplete. Project config may only turn a category off.

## inspect.categories.unused_exports

Per-category computation switches, all true by default. Off categories run no scans or refreshes and render as off, never incomplete. Project config may only turn a category off.

## inspect.categories.duplicates

Per-category computation switches, all true by default. Off categories run no scans or refreshes and render as off, never incomplete. Project config may only turn a category off.

## inspect.categories.cycles

Per-category computation switches, all true by default. Off categories run no scans or refreshes and render as off, never incomplete. Project config may only turn a category off.

## inspect.categories.complexity

Per-category computation switches, all true by default. Off categories run no scans or refreshes and render as off, never incomplete. Project config may only turn a category off.

## inspect.duplicates.expected_mirrors

Intentional mirror paths for duplicate suppression. Each source and mirror glob matches project-root-relative forward-slash paths; groups fully straddling the pair are counted as suppressed instead of reported.

## idle

Idle cleanup evicts indexes for a folder that no session is using and releases an unused checkout's in-memory indexes without removing its on-disk state.

## idle.root_ttl_minutes

Minutes without tool traffic before an unbound root's indexes are evicted. Default 30; values outside 5..=30 are clamped. Reclaimed state rebuilds on the next request. User and project tiers.

## idle.checkout_hours

Hours without use after which a checkout counts as idle: AFT drops its in-memory index state and deletes its index from disk. The next use builds it again. Projects with an open session and folders in index.roots are kept. Default 168 (one week); values outside 1..=8760 are clamped. Replaces views.idle_checkout_hours. User and project tiers. Applies live.

## backup.enabled

Master switch for agent-facing undo backups. When false aft_safety stays registered and reports that backups are disabled. User-only; project config is ignored.

## backup.max_depth

Per-file undo stack depth. User-only; project config is ignored.

## backup.max_file_size

Maximum existing-file size captured for undo, in bytes. Defaults to 64 MiB. User and project tiers may set it; explicit larger values are honored. Zero disables automatic snapshots. Mutations still proceed when capture is skipped.

## github

User-scoped GitHub integration gates. Project config cannot change capabilities or host-wide tool descriptions.

## github.write

Enable creating and editing issue and pull-request conversation comments. Implies github.read.

## gh_shim

Managed gh shim binary override. Whether the shim is used is github.shim; binary_path is the advanced AFT-image override.

## gh_shim.binary_path

Absolute deployed or development AFT binary used by the managed gh entry. Defaults to the running AFT image. User-scoped only.

## git.co_author

Git co-author attribution for AFT-spawned agent children: `off`, `auto`, or an explicit `Name <email>` identity. User and project tiers are accepted with project precedence.

## pi.tool_presentation

Pi and OMP tool presentation mode. 'top_level' registers tools with loadMode: essential on OMP so they appear at top level (default). 'host_default' uses host default loadMode (mounting tools under xd:// on OMP). User and project tiers are accepted with project precedence.

## pi.external_access_ask

Plain Pi only: ask before an AFT tool reaches a path outside the project. On (default), Pi's own terminal UI asks; print, JSON and RPC sessions have no screen to ask on and allow it without asking. Off, outside access is allowed without asking. Credentials, AFT's data folder, sandbox.read_deny and `file_access.outside_project: refuse` refuse either way. Does not apply on OMP, where OMP's approval mode (tools.approvalMode) decides through the tools' declared approval tiers. A project config may turn it on, never off.

## sandbox

**Command sandbox.** Choose how strictly AFT limits what agent shell commands can read and write.

Verified Alfonso worker shells default to `standard`. Other sessions default to `off`. Untrusted routes always use `strict`.

## sandbox.profile

User-selected sandbox profiles by role. Projects may only select a stricter profile (`off` < `credentials` < `standard` < `strict`). The old `relaxed` value is treated as `standard`.

## sandbox.write_allow

Additional absolute writable directories at the `strict` profile. At `credentials` and `standard`, they stay writable inside a `sandbox.write_deny` folder. User-scoped only; project config cannot add write access.

## sandbox.write_deny

**Extra protected folders.** Additional absolute folders that sandboxed commands may not change, at the `credentials` and `standard` profiles. `~` means your home folder. The project itself and folders you approved stay writable inside a protected folder; when `sandbox.write_allow` names the same folder, it is protected. At most 64 folders. Default: none. User-scoped only; project config can neither set nor shorten the list. Changes apply to new commands. See docs/config.md, "Protected folders".

## sandbox.read_deny

Additional absolute paths sandboxed commands may not read. AFT's file tools refuse these paths too, at every sandbox level. When AFT reads the settings files itself, as in standalone mode, project config may add deny entries but cannot remove user or built-in entries. When CortexKit supplies the settings, it takes these paths only from the user's settings.

## sandbox.escape

**Sandbox escape.** Choose whether a sandboxed main agent needs your approval to run a whole command or an eligible listed program outside its sandbox. This setting does not apply to workers or to approval for `sudo`, `su`, `doas` or `pkexec` program starts. Default: `ask`.

Values: `allow`, `ask`. This setting must be at the top level of the user settings file. Changes apply without restarting.

## sandbox.programs

Map program names to `ask` or `inside`. The map is empty by default. It controls [approval at program start](module/aft.md#when-a-program-starts), not approvals for a whole command. Set it in your user settings; project settings can't set it. Changes take effect for new commands without restarting. With Settings protection on, changing the map asks you to **Verify it's you**.

- `ask` uses the normal rules for a listed program. For your own program name, it asks on calls other than help, version and shell completion. The program must be on the command's `PATH` when the command starts.
- `inside` turns off the question for that name without opening its login files or service sockets. You can't set `sudo`, `su`, `doas` or `pkexec` to `inside`.
- Remove an entry to restore the default for that name.

The map accepts at most 200 names, each at most 64 characters, using only letters `A`–`Z` or `a`–`z`, digits, and `.`, `_`, `+` or `-`.

## approvals

An old setting. Use the "Verify it's you" switch in the settings of Approvals instead.

## approvals.card_check

An old setting. Use the "Verify it's you" switch in the settings of Approvals instead.

## bash

**Shell commands.** Control how agents run shell commands and how AFT handles their output.

Bash runtime configuration (runtime gate + rewrite + compress + background execution and user-only environment defaults). Registration of bash and its companions is controlled by disabled_tools. Replaces `experimental.bash.*`.

## bash.changed_files

Report watcher-observed project changes after bash commands. User opt-in; projects may only set off. Diff mode uses clean git before-images and bounded output.

## bash.enabled

Runtime gate for every bash operation, including bash_status/bash_write/bash_watch/bash_kill. When false they report bash_disabled; registration is controlled by disabled_tools.

## bash.compress

Compress bash output via per-tool compressors (git, cargo, npm, bun, pnpm, pytest, tsc, eslint, biome, vitest, prettier, ruff, mypy, go, golangci-lint, playwright, next) plus TOML filter pipeline. Adds `[cmpaft]` marker.

## bash.project_filters

**Project output filters.** Choose whether Bash uses output filters from projects you have not trusted. This setting has no effect when Bash output compression is off. Default: `trusted_only`.

`always` loads the project's output filters even if you have not trusted the project. `trusted_only` loads them only after you trust the project. Without a project root, neither option loads project filters. Set this key only at the top level of your user settings file; project settings and harness overrides are ignored. Changes apply to the next compression without a restart.

## bash.background

Allow agents to launch bash with `{ background: true }` for long-running tasks. Foreground bash always auto-promotes to background after the foreground wait window (default 15s) regardless of this flag. Applies to sessions that start after the change.

## bash.host_fallback

Break-glass host execution when AFT's module transport is unavailable. Project-settable. Every fallback command requires a fresh host permission prompt and runs without AFT rewrites, compression, or background support.

## bash.subagent_background

Allow subagents to run background bash. Default true because workers are multi-turn and wait with bash_watch; when false, subagent `background: true` requests are converted to foreground calls that block up to the hard cap.

## bash.detach_on_user_message

Default true. Set false to keep a shell wait blocking when a new user message arrives. Project-safe; `harnesses.opencode` and `harnesses.pi` can override the value in each config tier.

- In the old OpenCode and Pi plugins, this controls `wait: true` bash and synchronous `bash_watch`. The literal `&detach` still forces detachment; the plugin strips it before delivery and substitutes `(requested background detach)` if nothing else remains.
- On the CortexKit service, this controls `person_message` yields for eligible foreground bash (with or without `wait: true`) and blocking `bash_watch` calls in a person's own chat. The service uses the value resolved at route bind, so a change takes effect on the next bind. It does not interpret `&detach` in message text. Other yield reasons and managed chats are unaffected.

## bash.match_unreadable_text

OpenCode 2 only. When AFT cannot read a shell command, compare its text with your permission rules instead of always asking. Default false. User-only; project config is ignored. When it is on, a denied command that is built from variables or read from a file can run without a question.

## bash.db_schema_hints

Append AFT read-only database schema hints after missing-table or missing-column errors. SQLite on Unix only; supported literal database paths only. Project-safe.

## bash.long_running_reminder_enabled

Periodically remind the agent that a background bash task is still running. When false, completion is delivered but mid-flight reminders are suppressed.

## bash.foreground_wait_window_ms

How long foreground bash blocks before auto-promoting the task to background, in milliseconds. Minimum 5000; values below the floor are clamped up.

## bash.watch_sync_max_ms

Maximum synchronous bash_watch wait in milliseconds. Defaults to 120 seconds for short remaining waits; set to 1800000 to restore the old 30-minute cap.

## bash.worker_wait_max_ms

Longest a delegated worker (subagent) waits on one command before control returns to it, in milliseconds: a bash_watch without a timeout, or a bash call that blocks until the command finishes (wait: true, or every foreground call when subagent_background is false). The command keeps running in the background; the worker is told it is still running and can wait again or kill it. While a worker keeps waiting, the command's default 30-minute hard kill is pushed back by this much. Default 1800000 (30 minutes); values below 60000 are a config error. Project-safe.

## bash.linux_scope

Linux daemon scopes are on by default (user config only). User config can disable them. They hold sandboxed commands too, but not sandboxed PTY tasks. Standalone mode uses the usual spawn path. If systemd-run, the user manager, or cgroup access is unavailable, AFT uses the usual path.

## bash.linux_scope_max_runtime_secs

User-only Linux daemon scope ceiling in seconds. Worker waits do not extend it. An explicit timeout uses its own limit plus 60 seconds.

## bash.memory_limit_mib

Optional aggregate local-command memory cap in MiB. Off by default; projects may only lower a user cap. Remote runon jobs use server limits.

## bash.disclaim_privacy

On macOS, agent shells and governed gh commands do not inherit the supervisor's privacy grants. Default false. Live for future commands; user tier controls it and projects may only enable it. Protected folders such as ~/Downloads should be read with AFT's read tool. Accepted but inert on other platforms; unavailable spawn attributes refuse the command instead of inheriting grants.

## bash.powershell_tool

Pi-only fallback for manually mirroring Pi's optional PowerShell default tool when the host does not expose its enabled-tool registry. OpenCode never registers this tool. Applies to sessions that start after the change.

## bash.env

Fixed environment variables for local shell commands, at either tier. A project's names apply only while the project is trusted (aft doctor filters trust; a linked worktree inherits its main checkout); a user value wins when both tiers set the same name, and the first bash reply in a session names each applied variable with its tier, never its value. Per-call env values and the command's own export both override these. Names that hijack startup, redirect lookup roots, inject into interpreters or Git, or drive AFT, the sandbox, or a build worker are rejected at every tier; credentials, identity, proxy, and TLS-trust names are rejected at the project tier. These values never reach a runon build-server job unless a user name is listed in bash.runon_env.

## bash.runon_env

User-only list of bash.env names that are also sent to a runon build-server job. Every other bash.env value applies to local commands only; a project's values are never sent, even when their name is listed. Unlisted names appear in the job's "does not receive" disclosure.

## shell

User-only shell environment settings. Project configuration cannot select an environment provider.

## shell.env_provider

Opt-in per-project environment export, run in the command workdir under its sandbox. Omit to preserve AFT's default environment. direnv is unsupported on Windows.

## shell.env_provider.command

Provider argv. Defaults to mise env --json or direnv export json; required for custom.

## shell.env_provider.timeout_ms

100 to 10000, default 2000. The provider also has to fit in the time a bash call allows for starting its command: when less than `timeout_ms` of that is left, the provider gets what is left minus one second.

## shell.env_provider.watch

Custom provider watch files, checked at every ancestor. A custom provider with no watches runs on every call.

## experimental

Experimental opt-in features. May change between releases.

## experimental.lsp_ty

Run the experimental Python `ty` type checker alongside Pyright. Use lsp.python = 'ty' to select ty exclusively.

## lsp.idle_minutes

Minutes since the last AFT tool call on that repository. Default 60; integers are clamped to 5..=1440. Project config may only lower the user value. Applies live.

## lsp.idle_shutdown

Shut down idle language servers (default true). When false, servers still stop on unbind, eviction and shutdown. A project may turn idle shutdown on, never off. Applies live.

## lsp.max_servers

Maximum live language servers process-wide, including starts in progress. Evicts the least recently used client with no pending requests before refusing a start. Project config may only lower the user value. Zero prevents new starts.

## lsp.worker_rust_analyzers

Maximum rust-analyzer processes for worker sessions. Defaults to 2. A project may lower the user limit for its own root. Set 0 to prevent new worker rust-analyzers from starting. Applies live.

## lsp.disabled

Built-in LSP server ids to disable (e.g. ['python', 'biome']). The table under "Built-in servers" in docs/config.md lists every id.

## lsp.diagnostics_on_edit

Wait for inline LSP diagnostics on every edit/write/apply_patch call. Default: false.

## lsp.auto_install

Auto-install npm-distributed and GitHub-release LSP servers when the project needs them. Set false to require manual install on PATH.

## lsp.grace_days

Supply-chain grace window. AFT only installs versions that have been on the registry / GitHub releases for at least this many days. User pins via `lsp.versions` bypass this.

## lsp.versions

Per-package version pin map keyed by npm package or GitHub repo. Pins bypass the grace filter and any weekly version recheck (e.g. { 'typescript-language-server': '5.0.0', 'clangd/clangd': '21.1.0' }).

## url_fetch_allow_private

Allow `aft_outline`/`aft_zoom` URL fetches to request private/link-local hosts. Default: false (rejects RFC1918, loopback, and link-local).

## semantic.backend

Embedding backend. The default is Local AI Engine ('synapse') under CortexKit and 'fastembed' in standalone mode. 'fastembed' uses local ONNX runtime, 'openai_compatible' calls a configured OpenAI-style API, 'ollama' calls a local Ollama embedding endpoint, and 'synapse' dials CortexKit Synapse over SubC.

## semantic.model

Model identifier passed to the backend. Omit it to use Synapse's default embedding model or fastembed's all-MiniLM-L6-v2. Applies to sessions that start after the change.

## semantic.base_url

Base URL of the backend API endpoint. Required for openai_compatible. Default for ollama: http://localhost:11434.

## semantic.api_key

Name the CortexKit vault credential for the embedding provider using a `{vault:<credential id>}` reference. In standalone mode, use an `{env:NAME}` reference instead. User config only. Do not paste the key itself.

## semantic.timeout_ms

Background build embedding request timeout in milliseconds. Applies to sessions that start after the change.

## semantic.query_timeout_ms

Interactive query embedding deadline in milliseconds. Project-scoped configs cannot set this field; values are clamped to 500..30000.

## semantic.query_instruction

Query-only task instruction sent to the embedding backend: "auto" applies the model family's documented recipe (Qwen3-Embedding: the model-card retrieval task; fastembed and other families stay bare), "off" sends bare queries, any other value is used as literal task text. Never changes document vectors or the index fingerprint.

## semantic.max_batch_size

Maximum batch size used by the semantic embedding pipeline. Applies to sessions that start after the change.

## semantic.max_input_tokens

Whole-row input token budget for remote embedding backends. Absent keeps the MiniLM-era chunk caps. Fingerprinted: changing it rebuilds the semantic index. Applies to sessions that start after the change.

## semantic.max_files

Most project files to embed for semantic search (default 20000): a limit on embedding cost and time; files past it are not embedded. Raise it for remote backends that embed server-side. Applies to sessions that start after the change.

## search.rerank

Reranking of the top aft_search results. The default is Local AI Engine ('synapse') under CortexKit and 'off' in standalone mode.

## search.rerank.backend

Cross-encoder reranker for the head of aft_search results. The default is Local AI Engine ('synapse') under CortexKit and 'off' in standalone mode. Only prose questions are reranked, and exact matches keep their order. 'off' keeps fused order, 'onnx' runs a local model through ONNX Runtime (downloaded in the background on first use), 'remote' calls a Cohere-style /rerank endpoint, 'synapse' uses CortexKit Synapse. A project config may only set 'off'.

## search.rerank.model

Reranker model. For onnx: bge-reranker-base (default), bge-reranker-v2-m3, jina-reranker-v1-turbo or gte-reranker-modernbert-base. Required for remote; Synapse uses its default reranking model when none is set. User config only.

## search.rerank.endpoint

Base URL of the remote rerank endpoint; AFT appends /rerank. Prefix with tei+ for a TEI server. User config only.

## search.rerank.api_key

Name the CortexKit vault credential for the remote reranking server using a `{vault:<credential id>}` reference. In standalone mode, use an `{env:NAME}` reference instead. User config only. Do not paste the key itself.

## search.rerank.top_n

How many leading results are reranked (default 20, at most 200). User config only.

## search.rerank.timeout_ms

Reranking budget per search in milliseconds (default 1500, clamped to 50..15000). On timeout the fused order is kept. User config only.

## auto_update

OpenCode only: auto-refresh the cached @cortexkit/aft-opencode package when a newer channel version is published. User-scoped only — project configs cannot disable updates silently.

## bridge

Shared NDJSON bridge transport tuning (OpenCode and Pi). User-scoped only — project configs cannot set this block (bridge safety and per-machine transport budget).

## bridge.request_timeout_ms

Per-request bridge transport timeout in milliseconds. Default 30000. Raise on slow filesystems (WSL/DrvFs/NFS) where cold aft operations exceed the default.

## subc

Subconscious (subc) daemon transport selection. User-scoped only — a project config cannot redirect transport. Presence of connection_file switches AFT from a spawned child process to a daemon-supervised module.

## subc.connection_file

Absolute path to the Subconscious (subc) daemon connection file. When present (non-empty), the plugin talks to AFT as a daemon-supervised module over subc instead of spawning the aft binary; absent/empty means standalone NDJSON (the default). macOS default: ~/.local/share/cortexkit/run/subc-connection.json.

## subc.client_reaper

Close the plugin's Subconscious routes to a checkout after two consecutive checks find the folder missing. Off by default.

## remote_exec

Remote runs requested per bash call with runon. See docs/tools.md (bash: running on the remote build server).

## remote_exec.enabled

Offer bash's runon argument, which runs a command line on a remote Linux, Windows or macOS build machine (subc mode only). User-scoped: a project config may set false to turn remote runs off for itself, never true.

## remote_exec.default_demand

The runner demand a runon call without specifics runs under: "linux", "windows" or "macos", with the same options as runon. For Linux, use `,net` to request internet access or `,offline` to rule it out; otherwise Remote Builds settings decide. Never makes a call remote by itself. User-scoped only.

## harnesses

Per-harness overrides. The active harness applies its override after the base config within each tier: user base, user override, project base, project override. storage.cache_dir, durability.macos_full_sync and memory apply to the whole process; none can be overridden here. Nested harnesses are ignored; unknown harness names are reserved for forward compatibility.

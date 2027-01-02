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

Choose `dir` with the full path of a folder on a different disk. AFT creates only its own `aft/` folder inside it. If the disk goes away, caches turn off rather than falling back to the storage root. Use `main_disk` to put the caches back in the storage root. `default` behaves like leaving the setting out. Once you have used a separate folder, that keeps caches off. Set this in the top level of your user file. AFT builds fresh caches; it doesn't move the old ones. See [Rebuildable cache root](config.md#rebuildable-cache-root-storagecache_dir) for cleanup.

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

## disabled_tools

List the AFT tools to leave out of new personal OpenCode 2 or Pi chats. This does not turn off the app's own tools or affect Fonsos or workers. If you leave the list out, AFT defaults to `["aft_move", "aft_delete"]`. An explicit user list replaces the defaults. A project can add names, but cannot turn off undo or an AFT tool that replaces one of the app's own.

## file_access

**File access.** Settings for how AFT tools access files and folders.

## file_access.outside_project

The default, `ask_to_change`, lets a Fonso read outside the project and asks before a change. With `ask`, it asks before reading too. `ask_to_change` also lets personal OpenCode 2 and Pi chats read outside the project, subject to the app's permission rules. Other safety checks still apply.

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

List absolute paths sandboxed commands cannot read. AFT's file tools refuse them at every sandbox level. CortexKit takes this list from user settings.

## sandbox.escape

**Sandbox escape.** Choose whether a sandboxed main agent needs your approval to run a whole command or an eligible listed program outside its sandbox. This setting does not apply to workers or to approval for `sudo`, `su`, `doas` or `pkexec` program starts. Default: `ask`.

Values: `allow`, `ask`. This setting must be at the top level of the user settings file. Changes apply without restarting.

## sandbox.programs

Map program names to `ask` or `inside`. The map is empty by default. It controls [approval at program start](module/aft.md#when-a-program-starts), not approvals for a whole command. Set it in your user settings; project settings can't set it. Changes take effect for new commands without restarting. With Settings protection on, changing the map asks you to **Verify it's you**.

- `ask` uses the normal rules for a listed program, such as `podman` or `buildah`. For your own program name, it asks on calls other than help, version and shell completion. The program must be on the command's `PATH` when the command starts.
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

Set to `false` to make bash and its companion operations report `bash_disabled`.

## bash.compress

Compress bash output via per-tool compressors (git, cargo, npm, bun, pnpm, pytest, tsc, eslint, biome, vitest, prettier, ruff, mypy, go, golangci-lint, playwright, next) plus TOML filter pipeline. Adds `[cmpaft]` marker.

## bash.filters

Define named filters for compressed shell output. Use the same sections as in a TOML filter, written as JSON. See [the configuration example](config.md#project-output-filters) and the [module settings](module/aft.md#bashfilters).

## bash.project_filters

The default, `trusted_only`, uses project filter settings when Settings protection is on and you have approved the project's settings. A project that AFT trusted before stays trusted. `always` uses project filters without approval. Approving settings does not approve files in the project's old `.cortexkit/aft/filters/` folder. This is a user setting. It has no effect when compression is off.

## bash.background

Allow agents to launch bash with `{ background: true }` for long-running tasks. Foreground bash always auto-promotes to background after the foreground wait window (default 15s) regardless of this flag. Applies to sessions that start after the change.

## bash.detach_on_user_message

In a personal OpenCode 2 or Pi chat, a new message can end a foreground shell wait or a blocking `bash_watch`. The command keeps running. Set this to `false` to keep waiting. The change applies to new chats and does not affect Fonsos or workers.
## bash.db_schema_hints

Append AFT read-only database schema hints after missing-table or missing-column errors. SQLite on Unix only; supported literal database paths only. Project-safe.

## bash.long_running_reminder_enabled

Periodically remind the agent that a background bash task is still running. When false, completion is delivered but mid-flight reminders are suppressed.

## bash.foreground_wait_window_ms

How long foreground bash blocks before auto-promoting the task to background, in milliseconds. Minimum 5000; values below the floor are clamped up.

## bash.watch_sync_max_ms

Maximum synchronous bash_watch wait in milliseconds. Defaults to 120 seconds for short remaining waits; set to 1800000 to restore the old 30-minute cap.

## bash.worker_wait_max_ms

Longest wait on one command in a delegated session, in milliseconds. It also caps blocking `bash` calls in a main session. The command keeps running after the wait ends. A new worker wait can extend the default command deadline, but never overrides an explicit `timeout`. Default: 1800000 (30 minutes). Values below 60000 are refused.

## bash.linux_scope

On Linux, commands use systemd user scopes by default. Turn this off in user settings. Sandboxed terminal commands do not use these scopes. If systemd isn't available, AFT uses its usual launch path.

## bash.linux_scope_max_runtime_secs

User-only Linux daemon scope ceiling in seconds. Worker waits do not extend it. An explicit timeout uses its own limit plus 60 seconds.

## bash.memory_limit_mib

Optional aggregate local-command memory cap in MiB. Off by default; projects may only lower a user cap. Remote runon jobs use server limits.

## bash.disclaim_privacy

On macOS, agent shells and governed gh commands do not inherit the supervisor's privacy grants. Default false. Live for future commands; user tier controls it and projects may only enable it. Protected folders such as ~/Downloads should be read with AFT's read tool. Accepted but inert on other platforms; unavailable spawn attributes refuse the command instead of inheriting grants.

## bash.env

Add variables to local shell commands. Project values count when Settings protection is on and you have approved the project's settings. A project that AFT trusted before stays trusted. User values win when both set a name. Per-call values and the command's own exports win over settings. AFT lists the names it applied, not the values. AFT refuses names that can change what code runs or how sign-ins work. Don't put secrets here.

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

Local AI Engine (`synapse`) is the default. `fastembed` runs a model locally through ONNX Runtime. `openai_compatible` uses an OpenAI-style API, and `ollama` uses a local Ollama endpoint.

## semantic.model

Model identifier passed to the backend. Omit it to use Synapse's default embedding model or fastembed's all-MiniLM-L6-v2. Applies to sessions that start after the change.

## semantic.base_url

Base URL of the backend API endpoint. Required for openai_compatible. Default for ollama: http://localhost:11434.

## semantic.api_key

Name the Credential Vault entry using `{vault:<credential id>}`. User settings only. Do not paste the key itself.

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

Reranking changes the order of the top search results. The default is Local AI Engine (`synapse`).

## search.rerank.backend

Only prose questions are reranked. Exact matches keep their order. `off` keeps the original order, `onnx` runs a local model, `remote` calls a Cohere-style `/rerank` endpoint, and `synapse` uses Local AI Engine. A project can only choose `off`.

## search.rerank.model

Reranker model. For onnx: bge-reranker-base (default), bge-reranker-v2-m3, jina-reranker-v1-turbo or gte-reranker-modernbert-base. Required for remote; Synapse uses its default reranking model when none is set. User config only.

## search.rerank.endpoint

Base URL of the remote rerank endpoint; AFT appends /rerank. Prefix with tei+ for a TEI server. User config only.

## search.rerank.api_key

Name the Credential Vault entry using `{vault:<credential id>}`. User settings only. Do not paste the key itself.

## search.rerank.top_n

How many leading results are reranked (default 20, at most 200). User config only.

## search.rerank.timeout_ms

Reranking budget per search in milliseconds (default 1500, clamped to 50..15000). On timeout the fused order is kept. User config only.

## remote_exec

Remote runs requested per bash call with runon. See docs/tools.md (bash: running on the remote build server).

## remote_exec.enabled

Offer bash's runon argument, which runs a command line on a remote Linux, Windows or macOS build machine (subc mode only). User-scoped: a project config may set false to turn remote runs off for itself, never true.

## remote_exec.default_demand

The runner demand a runon call without specifics runs under: "linux", "windows" or "macos", with the same options as runon. For Linux, use `,net` to request internet access or `,offline` to rule it out; otherwise Remote Builds settings decide. Never makes a call remote by itself. User-scoped only.

## harnesses

Use `harnesses.opencode` for OpenCode 2, `harnesses.pi` for Pi, or `harnesses.runner` for Model Runner. MCP and federated connections use `mcp:<client>` and `fed:<fingerprint>`. AFT combines the user base, user override, project base, and project override, in that order. Process-wide settings such as `storage.cache_dir`, `durability.macos_full_sync` and `memory` cannot be overridden per app.

## Settings kept for AFT 0.x

AFT 1.0 accepts these keys so both versions can share one file, but does not use them: `auto_update`, `bridge`, `subc`, `pi`, `configure_warnings_delivery`, `bash.host_fallback`, `bash.subagent_background`, `bash.match_unreadable_text`, and `bash.powershell_tool`. CortexKit manages AFT updates.

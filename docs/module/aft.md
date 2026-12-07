# Agent Foundational Toolkit

Agent Foundational Toolkit (AFT) is the CortexKit module that gives agents fast code search, structure-aware reading and editing, code health checks, shell tools and undo backups. `ck setup` installs it, and agents running under CortexKit receive its tools without a separate plugin. You control AFT on CortexKit's Settings page or in its JSONC (JSON with comments) settings files. Run `ck health aft` to check whether it is running and healthy.

## What it does

AFT gives an agent a practical programming environment instead of making it read whole files and parse noisy command output:

- **Understand code:** outline files and directories, inspect one symbol, search by words or meaning, follow calls and data flow, and inspect errors, unused code, duplicates and dependency cycles.
- **Change code:** read and write files, replace text or named symbols, apply multi-file patches, and make structural syntax-tree edits. AFT can format and validate changes and keeps undo history.
- **Run commands:** run foreground, background and interactive terminal commands, compress command output, and inspect, wait for or stop tasks.
- **Work with GitHub:** when enabled, read issue and pull-request discussions and post or edit conversation comments.
- **Recover:** use per-file undo history and named checkpoints, and restore earlier file contents without depending on the agent's chat history.

AFT supplies tools to [Model Runner](https://docs.cortexkit.io/modules/broca) and to Third-Party Harnesses for OpenCode, Pi and Claude Code, with no separate plugin required under CortexKit. It uses [Message Bus](https://docs.cortexkit.io/modules/ckbus) for daemon-supervised module connections and remote runs. It can use [Local AI Engine](https://docs.cortexkit.io/modules/synapse) for local embedding and reranking models, and [Credential Vault](https://docs.cortexkit.io/modules/claustrum) for credentials under your rules.

## How to use it

### Use AFT with CortexKit

If you have not set up CortexKit yet, run:

```sh
ck setup
```

Setup installs AFT as a module. There is no plugin to register and no separate AFT setup command to run. Agents using [Model Runner](https://docs.cortexkit.io/modules/broca), and OpenCode, Pi or Claude Code agents using Third-Party Harnesses, receive AFT's tools automatically.

Use `ck health aft` to check whether the module is running and healthy, and `ck module logs aft` to read its logs.

### Ask your agent to use the tools

Once the module is installed, ask for the outcome in ordinary language. For example, ask the agent to outline a module before changing it, find code by meaning, trace who calls a function, run the relevant tests in the background, or undo its last edit. The agent chooses the AFT tools and arguments; you do not need to call each tool yourself.

### Change settings

Use CortexKit's Settings page, or edit the JSONC files directly:

- User settings: `~/.config/cortexkit/aft.jsonc`
- Project settings: `<project>/.cortexkit/aft.jsonc`

Project settings override compatible user settings for that project. Security-sensitive settings are user-only or can only be tightened by a project. The `harnesses` object can override selected settings for one agent app. Omit an optional setting rather than setting it to `null`.

Each setting below states when its change applies. “Live” means AFT applies it without a module restart, usually to subsequent operations; an operation already running keeps the settings it started with. “New sessions” means to start another agent session. “Module restart” means to restart AFT.

### Use AFT on its own

For OpenCode, Pi and OMP (oh-my-pi) without CortexKit, install the standalone plugin by running:

```sh
npx @cortexkit/aft@latest setup
```

This setup path detects installed hosts, asks which ones to configure and registers the matching plugin. Start a new agent session afterwards. To target one host, add `--harness opencode`, `--harness pi` or `--harness omp`.

For unattended standalone setup, `setup --plan` prints the available features as JSON, `setup --answers <file|->` applies choices from a JSON answers file or standard input, and `setup --yes` accepts the proposed defaults for settings that are not already in your file.

### Check or repair an installation

With CortexKit, run `ck health aft` to confirm that the module is running and healthy, and `ck doctor` for AFT's configuration, logs and free disk space. For a standalone plugin install, run `npx @cortexkit/aft@latest doctor` for the fuller host and plugin checks. It reports host and plugin registration, cached program versions, configuration errors, local model runtime availability, storage sizes and log status. Use `doctor --fix` when you want AFT to propose and apply supported repairs.

## Features

### Code reading and navigation

- Read files and directories with line ranges, images and PDF detection, and optional reads at a Git revision.
- Outline source files, directories and remote Markdown or HTML pages, then zoom into selected symbols or sections.
- Follow callers, callees, impact, execution paths and data flow across a workspace.
- Inspect merge conflicts and code health, including language-server diagnostics, to-do comments, dead code, unused exports, duplicates, cycles and complexity.
- Results distinguish complete answers from partial ones and name files or search indexes that could not be covered.

### Search

- Regex search and file discovery use a persistent text index, with a filesystem scan as a disclosed fallback.
- Hybrid search combines exact code matching with search by meaning. Under CortexKit, AFT uses Local AI Engine for embeddings by default. Standalone AFT uses fastembed on the CPU and can download its model. You can also choose an OpenAI-compatible or Ollama embedding provider.
- CortexKit uses Local AI Engine by default to rerank the top results for plain-language queries. Standalone AFT leaves reranking off unless configured. Exact matches retain their priority.
- Indexes honor `.gitignore` and an optional `.aftignore` file.

### Editing and recovery

- Replace exact or fuzzy text, replace a complete named symbol, batch edits, and apply changes across files.
- Use syntax-tree patterns for structural search and replacement. Agents change import statements with `edit`, just like other code.
- Create parent directories during writes, run a configured formatter or checker, and request language-server diagnostics after edits.
- Undo, restore and checkpoint operations use persistent per-file backups. Move and delete tools are available but off by default.

AFT provides source outlines and edits for TypeScript, JavaScript, Python, Rust, Go, C, C++, C#, CUDA, Metal, Java, Kotlin, Scala, Swift, Ruby, PHP, Lua, Perl, Zig, Bash, HTML, Markdown, YAML, JSON, TOML, Nix, Solidity, Pascal, R, Groovy, Objective-C and Vue. Support for syntax-tree patterns, refactoring and search by meaning varies by language. Text search works across text files regardless of language.

### Shell and remote runs

- Run commands with output compression and optional command rewriting into AFT's structured tools. The `bash` tool requires a short, human-readable `description` of the command.
- Start background tasks and interactive terminal sessions, inspect their output, write to a terminal, wait for completion or stop a task.
- Optionally report files changed while a command ran, load a project environment through `mise`, `direnv` or a custom provider, and limit local command memory.
- The `bash` tool offers `runon` and `return_paths` only in sessions configured to offer remote builds. `runon` sends a command to a remote build machine; `return_paths` lists files to copy back. Standalone sessions and sessions hosted on Windows do not offer either argument. Nothing runs remotely unless the agent requests it or an existing automation routes it there.
- Remote Linux jobs can request CPU, memory and outbound network access. Windows jobs run in Git Bash and can request memory, but not CPU or network access. macOS jobs take no resource options.

Pi and OMP do not register AFT's `apply_patch` or `glob` tools; their other supported AFT tools remain available. On OMP, you can choose top-level tools or the host's default tool placement.

## Security

### File and folder access

AFT checks protected paths independently of the shell sandbox. Credentials, CortexKit's private data and state, AFT's storage and daemon connection files remain blocked where the active policy requires it. The CortexKit settings folder is not a secret store: agents may read and propose changes there, so keep credentials in Credential Vault instead.

`restrict_to_project_root` is off by default. When enabled in user settings, write-capable AFT file operations refuse paths outside the resolved project root. Saved folder grants and Pi's outside-project prompt do not override protected paths or this restriction. In print, JSON and RPC Pi sessions there is no terminal prompt; review the `pi.external_access_ask` behavior before relying on interactive approval.

### Shell sandbox levels

The sandbox profile is selected separately for delegated workers and other sessions. Authenticated delegated workers default to `relaxed`; other sessions default to `off`. Unverified clients always use `strict`. This includes Model Context Protocol (MCP) clients, which are apps that connect to AFT to call its tools. A project can select a stricter profile but cannot loosen the user's choice, and only user settings can add writable folders.

| Platform | `off` | `relaxed` | `strict` |
| --- | --- | --- | --- |
| macOS | No operating-system sandbox; file-tool checks still apply. | Allows most operations but enforces fixed read and write denies for credentials, private data and other protected paths. | Uses the native jail; writes are limited to the project, private task temporary storage, configured grants and build caches. |
| Linux | No operating-system sandbox; file-tool checks still apply. | Broad access is preserved, and credential and write denies are reported as unenforced; this is not a secret or write boundary. | Uses a Landlock allowlist and requires Landlock ABI 3 or newer. Unavailable enforcement fails closed; aliases, existing descriptors, Unix sockets and other documented kernel limits remain outside its guarantee. |
| Windows | Runs without an operating-system sandbox. | Runs with full user rights and reports filesystem denies as unenforced; this is not a secret or write boundary. | Refuses the command because no Windows enforcement backend is available. Consequently, a connection forced to `strict` cannot run shell commands on Windows. |

Live profile changes affect new commands, not commands already running. `sandbox.read_deny` adds blocked read paths, with project entries accumulating; `sandbox.write_allow` adds user-approved write grants to `strict`, not exceptions to `relaxed` denies.

On macOS, sandboxed commands cannot run setuid tools such as `ps` and `top`; use `pgrep` or `pkill`, or select `off` when such a command is genuinely required. On Linux, strict mode does not mediate Unix-domain socket connections and cannot remove every alias or hard-link risk. On Windows, use `off` or `relaxed` for shell commands.

### GitHub command filtering

The managed `gh` filter is off by default. With `github.shim` enabled, AFT places its managed entry on agent shell paths and checks commands against both a signed routing list and the classifier built into the running AFT version. Unclassified commands are refused. Recognized reads and local-only commands can pass through; governed conversation writes use the configured bot identity; administration requires an explicit operator bypass and is audited. Workers cannot write to GitHub through the filter.

This filter prevents accidental writes under your GitHub login; it is not an absolute process boundary. A shell that changes its environment or invokes the upstream `gh` program directly can bypass it, so use the operating-system sandbox and credential controls where that risk matters. With the filter off, an ordinary main-agent shell uses your own `gh` login, while a jailed worker refuses native GitHub commands rather than inheriting that login.

### Secrets, storage and network use

Agent child environments do not inherit daemon credentials. Before an off-host run, AFT removes environment variables whose names identify tokens, keys, credentials or other secrets, as well as CortexKit control variables, and names what it removed. Values from `bash.env` stay local unless you list their names in `bash.runon_env`; project values are never forwarded to a remote runner.

AFT stores indexes, databases, undo backups, background-task records and logs locally. On macOS and Linux the default is `~/.local/share/cortexkit/aft`, with `XDG_DATA_HOME` and `AFT_STORAGE_DIR` overrides. On Windows the default is `%LOCALAPPDATA%/cortexkit/aft`, with documented folder fallbacks and the same environment override. Unix storage is opened with owner-only permissions. A separate existing cache parent can be selected with `storage.cache_dir`; durable state remains in the storage root.

Under CortexKit, Local AI Engine runs the default embedding and ranking models on your computer. Standalone AFT also computes embeddings locally by default, using fastembed on the CPU, and may download its runtime and model. If you configure a remote embedding provider, it receives the code chunks needed for embedding. A remote reranker receives the query and candidate text needed for reranking. A requested remote run works on a copy of the checkout on the selected build runner. URL tools fetch the requested remote document, and private, loopback and link-local addresses are refused unless `url_fetch_allow_private` is enabled.

`doctor --issue` writes a local report first, removes secrets, your username and home path from its logs, and asks you to review it. Nothing is submitted until you explicitly confirm.

## Settings

These are index-free JSON-pointer keys: array entries and user-chosen map keys do not add a path segment. Descriptions are the setting summaries published by AFT. Defaults shown as “not set” mean the key is absent; conditional and automatic defaults are called out explicitly.

### `/memory`

Choose lean to use less memory with slower builds, or balanced; by default, AFT picks from this machine's RAM.

- **Default:** Automatic: `lean` below 8 GiB of RAM and `balanced` otherwise; unreadable RAM selects `balanced`.
- **Allowed values:** `"lean"`, `"balanced"`.
- **When it applies:** Live for subsequent operations.

### `/durability`

Set how AFT makes sure its own files reach the disk.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/durability/macos_full_sync`

Make AFT's file writes survive a power loss, at some cost in speed, when this machine's operating system supports it. The setting is ignored on Linux and Windows.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/storage`

Set where AFT keeps its data on this machine.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/storage/cache_dir`

Choose where AFT keeps its disk caches.

- **Default:** `{"kind":"default"}`.
- **Allowed values:** An object: `{"kind":"default"}`, `{"kind":"main_disk"}`, or `{"kind":"dir","path":"<existing absolute folder>"}`.
- **When it applies:** After an AFT module restart.

### `/$schema`

Link to the schema that lets editors check and complete this file.

- **Default:** Not set.
- **Allowed values:** A string.
- **When it applies:** Live for subsequent operations.

### `/edit_mode`

Choose how agents read and edit files. Applies to sessions that start after the change. Hashline mode adds content tags to reads and uses patch-based edits.

- **Default:** `"default"`.
- **Allowed values:** `default` or `hashline`.
- **When it applies:** New sessions after the change.

### `/format_on_edit`

Format each file with its language's formatter after an agent edits it; off by default.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/revision_reads`

Let agents read a file as it was at a past Git revision, such as a branch, tag or commit.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/formatter_timeout_secs`

Stop a formatter that runs longer than this many seconds and report formatting as skipped.

- **Default:** `10`.
- **Allowed values:** An integer from `1` through `600`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/type_checker_timeout_secs`

Stop a type checker that runs longer than this many seconds; the default is 30.

- **Default:** `30`.
- **Allowed values:** An integer from `1` through `600`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/validate_on_edit`

Auto-validate after edits: 'syntax' (tree-sitter parse check) or 'full' (also runs type checker).

- **Default:** Not set.
- **Allowed values:** `"syntax"`, `"full"`.
- **When it applies:** Live for subsequent operations.

### `/formatter`

Choose a formatter for each language, instead of AFT's default.

- **Default:** `{}`.
- **Allowed values:** An object keyed by language. Values are `biome`, `oxfmt`, `prettier`, `deno`, `ruff`, `black`, `rustfmt`, `goimports`, `gofmt`, `nixfmt` or `none`; `nixfmt` is valid only for the `nix` key.
- **When it applies:** Live for subsequent operations.

### `/checker`

Choose a type checker for each language, instead of AFT's default.

- **Default:** `{}`.
- **Allowed values:** An object keyed by language. Values are `tsc`, `tsgo`, `biome`, `pyright`, `ruff`, `cargo`, `go`, `staticcheck` or `none`.
- **When it applies:** Live for subsequent operations.

### `/configure_warnings_delivery`

Choose how AFT tells you that a formatter, type checker or language server is missing.

- **Default:** `"toast"`.
- **Allowed values:** `"toast"`, `"log"`, `"chat"`.
- **When it applies:** Live for subsequent operations.

### `/disabled_tools`

List the AFT tools to turn off; by default, the move and delete tools are off.

- **Default:** `["aft_delete","aft_move"]`.
- **Allowed values:** A list of strings.
- **When it applies:** After an AFT module restart.

### `/restrict_to_project_root`

Refuse file changes outside the project folder; off by default.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/indexes`

Choose which search indexes AFT builds in the background.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/indexes/trigram`

Build a text index that makes grep, glob and search faster; when off, they scan the folder.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/indexes/semantic`

Build an index that lets search find code by meaning; it can download a model and use CPU.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/indexes/callgraph`

Persisted call-graph store used by aft_callgraph and enrichment.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/index`

Keep search indexes for folders that you choose, even when no session is open in them.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/index/roots`

List the folders to keep indexed and the indexes to build for each folder.

- **Default:** `[]`.
- **Allowed values:** A list of objects; see the member settings below.
- **When it applies:** After an AFT module restart.

### `/index/roots/path`

List the folders to keep indexed and the indexes to build for each folder.

- **Default:** Required for each folder entry.
- **Allowed values:** An absolute folder path as a string; `~` is expanded.
- **When it applies:** After an AFT module restart.

### `/index/roots/indexes`

List the folders to keep indexed and the indexes to build for each folder.

- **Default:** Required for each folder entry.
- **Allowed values:** A non-empty list containing `search`, `semantic` or `callgraph`, without duplicates; selecting `semantic` also adds `search`.
- **When it applies:** After an AFT module restart.

### `/inspect`

Set up code health checks for the project.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/inspect/enabled`

Let agents run code health checks.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/inspect/diagnostics_timeout_ms`

Wait up to this many milliseconds for language servers to report errors during a health check.

- **Default:** `120000`.
- **Allowed values:** A positive integer; the effective wait is clamped to `10000` through `600000` ms.
- **When it applies:** Live for subsequent operations.

### `/inspect/tier2_pass_timeout_ms`

Stop one deep code scan after this many milliseconds.

- **Default:** `600000`.
- **Allowed values:** A positive integer.
- **When it applies:** Live for subsequent operations.

### `/inspect/categories`

Choose which kinds of code health checks run.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/inspect/categories/diagnostics`

Report errors and warnings from the project's language servers.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/inspect/categories/todos`

Find to-do comments in the code.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/inspect/categories/dead_code`

Find code that nothing uses.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/inspect/categories/unused_exports`

Find exports that no other file uses.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/inspect/categories/duplicates`

Find blocks of code that repeat in more than one place.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/inspect/categories/cycles`

Find files and modules that depend on each other in a loop.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/inspect/categories/complexity`

Find functions that are hard to follow because they are too complex.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/inspect/duplicates`

Duplicate suppression config for the duplicates inspect category.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/inspect/duplicates/expected_mirrors`

List file pairs that are meant to be copies, so the duplicate check does not report them.

- **Default:** `[]`.
- **Allowed values:** A list of objects; see the member settings below.
- **When it applies:** Live for subsequent operations.

### `/inspect/duplicates/expected_mirrors/source`

List file pairs that are meant to be copies, so the duplicate check does not report them.

- **Default:** Required for each mirror pair.
- **Allowed values:** A string.
- **When it applies:** Live for subsequent operations.

### `/inspect/duplicates/expected_mirrors/mirror`

List file pairs that are meant to be copies, so the duplicate check does not report them.

- **Default:** Required for each mirror pair.
- **Allowed values:** A string.
- **When it applies:** Live for subsequent operations.

### `/idle`

Set how long AFT keeps index data for folders and checkouts that no session is using.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/idle/root_ttl_minutes`

Free a folder's search indexes from memory after this many minutes without tool use.

- **Default:** `30`.
- **Allowed values:** An integer; the effective value is clamped to `5` through `30`.
- **When it applies:** Live for subsequent operations.

### `/idle/checkout_hours`

Free a checkout's memory after it goes unused for this many hours; the default is one week.

- **Default:** `168`.
- **Allowed values:** An integer; the effective value is clamped to `1` through `8760`.
- **When it applies:** Live for subsequent operations.

### `/backup`

Set how AFT keeps undo backups of the files that agents change.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/backup/enabled`

Keep backups of the files agents edit, so you can undo their changes.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** After an AFT module restart.

### `/backup/max_depth`

Set how many undo steps AFT keeps for each file.

- **Default:** `20`.
- **Allowed values:** A positive integer.
- **When it applies:** After an AFT module restart.

### `/backup/max_file_size`

Set the largest file, in bytes, that AFT backs up before an edit; zero turns automatic backups off.

- **Default:** `67108864`.
- **Allowed values:** An integer greater than or equal to `0`.
- **When it applies:** Live for subsequent operations.

### `/github`

Choose what agents can do on GitHub.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/github/shim`

Interpose the governed gh shim in agent child PATHs.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/github/read`

Enable structured `issue://` and `pr://` reads. Setting `github.write` to `true` also enables these reads so agents can see each comment's numbered position in the discussion and refer to it when editing.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** After an AFT module restart.

### `/github/write`

Let agents post and edit comments on issues and pull requests, which also lets them read these.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** After an AFT module restart.

### `/gh_shim`

Choose which program runs AFT's managed gh command.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/gh_shim/binary_path`

Set the absolute path of the AFT program that runs the managed gh command; by default, the running one.

- **Default:** The running AFT program.
- **Allowed values:** A non-empty absolute path.
- **When it applies:** After an AFT module restart.

### `/git`

Choose how commits that agents make name a co-author.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/git/co_author`

Add a co-author to commits that agents make: off, auto, or a Name <email> that you choose.

- **Default:** `"off"`.
- **Allowed values:** `off`, `auto`, or a string in the form `Name <email>`.
- **When it applies:** Live for subsequent operations.

### `/pi`

Settings that apply only to the Pi and OMP agent apps.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/pi/tool_presentation`

In Pi and OMP, choose whether AFT tools show at the top level or where the host puts them.

- **Default:** `"top_level"`.
- **Allowed values:** `top_level` or `host_default`.
- **When it applies:** Live for subsequent operations.

### `/pi/external_access_ask`

In Pi, ask before an AFT tool reaches a path outside the project.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/sandbox`

Choose how strictly AFT limits what agent shell commands can read and write.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/sandbox/profile`

Choose the sandbox level for each kind of session.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/sandbox/profile/worker`

Choose the shell sandbox level for a delegated worker. Project settings can move up from `off` to `relaxed` to `strict`, but cannot move down from the level set in user settings.

- **Default:** `"relaxed"`.
- **Allowed values:** `"off"`, `"relaxed"`, `"strict"`.
- **When it applies:** Live for subsequent operations.

### `/sandbox/profile/head`

Choose the shell sandbox level for sessions other than delegated workers. Project settings can make this level stricter, but not less restrictive than the level set in user settings.

- **Default:** `"off"`.
- **Allowed values:** `"off"`, `"relaxed"`, `"strict"`.
- **When it applies:** Live for subsequent operations.

### `/sandbox/write_allow`

List more absolute folders that sandboxed commands may write to.

- **Default:** `[]`.
- **Allowed values:** A list of strings.
- **When it applies:** Live for subsequent operations.

### `/sandbox/read_deny`

List more absolute paths that sandboxed commands may not read.

- **Default:** `[]`.
- **Allowed values:** A list of strings.
- **When it applies:** Live for subsequent operations.

### `/bash`

Control how agents run shell commands and how AFT handles their output.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/bash/changed_files`

After each shell command, report the project files that the command changed.

- **Default:** `"off"`.
- **Allowed values:** `"off"`, `"list"`, `"diff"`.
- **When it applies:** Live for subsequent operations.

### `/bash/enabled`

Let agents run shell commands; when off, AFT refuses every shell command.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/rewrite`

Rewrite common bash commands (cat, grep, find, sed, ls) into AFT tool calls for faster, formatted output.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/compress`

Shorten the output of common build, test and Git commands so agents read less noise.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/background`

Let agents run long shell commands in the background. Applies to sessions that start after the change.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** New sessions after the change.

### `/bash/host_fallback`

When AFT's command service is down, run shell commands directly on this machine after you approve each one.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/subagent_background`

Let subagents run shell commands in the background.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/detach_on_user_message`

Stop waiting on a long shell command when you send a new message. Applies to sessions that start after the change.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** New sessions after the change.

### `/bash/db_schema_hints`

Add a database schema hint when a command fails on a missing SQLite table or column. These SQLite hints are available on macOS and Linux, not Windows.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/long_running_reminder_enabled`

Remind the agent from time to time that a background shell command is still running.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/long_running_reminder_interval_ms`

Interval in milliseconds between mid-flight reminders for a still-running background bash task.

- **Default:** `600000`.
- **Allowed values:** A positive integer.
- **When it applies:** Live for subsequent operations.

### `/bash/foreground_wait_window_ms`

Move a shell command to the background after it runs for this many milliseconds.

- **Default:** `15000`.
- **Allowed values:** A positive integer; values below `5000` are clamped to `5000`.
- **When it applies:** Live for subsequent operations.

### `/bash/watch_sync_max_ms`

Set the longest time, in milliseconds, that one wait on a background command can block the agent.

- **Default:** `120000`.
- **Allowed values:** A positive integer; the effective value is clamped to `1000` through `1800000`.
- **When it applies:** Live for subsequent operations.

### `/bash/worker_wait_max_ms`

Set the longest time, in milliseconds, that a subagent waits on one command before it gets control back.

- **Default:** `1800000`.
- **Allowed values:** An integer of at least `60000`; lower values are a configuration error, and very large values are capped to leave a transport reply margin.
- **When it applies:** Live for subsequent operations.

### `/bash/linux_scope`

On Linux, group each shell command's processes so AFT can limit and stop them together. The setting has no effect on macOS or Windows.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/linux_scope_max_runtime_secs`

On Linux, stop a shell command that runs longer than this many seconds unless it sets its own time limit. The setting has no effect on macOS or Windows.

- **Default:** `86400`.
- **Allowed values:** An integer from `1` through `4294967295`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/bash/memory_limit_mib`

Limit the total memory, in MiB, that local shell commands can use; off by default.

- **Default:** Not set; no aggregate local-command memory limit.
- **Allowed values:** An integer from `1` through `4294967295`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/bash/disclaim_privacy`

On macOS, stop agent shell commands from using the privacy access that macOS gave the app; other systems ignore this setting.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bash/powershell_tool`

In Pi, add the PowerShell tool when Pi does not report which of its tools are on. Applies to sessions that start after the change.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** New sessions after the change.

### `/bash/env`

Set environment variables for every local shell command that agents run.

- **Default:** `{}`.
- **Allowed values:** An object mapping environment variable names to string values. Names that can hijack startup, lookup roots, interpreters, Git, AFT or a build worker are refused.
- **When it applies:** Live for subsequent operations.

### `/bash/runon_env`

Choose which variables set in bash.env also go to commands on the remote build server.

- **Default:** `[]`.
- **Allowed values:** A list of strings.
- **When it applies:** Live for subsequent operations.

### `/shell`

Set up the environment that shell commands start with.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/shell/env_provider`

Load each project's environment variables before shell commands run; off by default.

- **Default:** Not set; commands keep AFT's default environment.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/shell/env_provider/kind`

`mise` (runs `mise env --json`), `direnv` (runs `direnv export json`; not supported on Windows) or `custom`.

- **Default:** Required when `env_provider` is set.
- **Allowed values:** `"mise"`, `"direnv"`, `"custom"`.
- **When it applies:** Live for subsequent operations.

### `/shell/env_provider/command`

Set the command that prints the project's environment; a custom loader needs one.

- **Default:** `mise env --json` for `mise`, `direnv export json` for `direnv`; required for `custom`.
- **Allowed values:** A non-empty argument list of strings without NUL bytes; the first argument is the program.
- **When it applies:** Live for subsequent operations.

### `/shell/env_provider/timeout_ms`

Stop the environment loader after this many milliseconds.

- **Default:** `2000`.
- **Allowed values:** An integer from `100` through `10000`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/shell/env_provider/watch`

List the files whose changes make a custom loader run again.

- **Default:** `[]`.
- **Allowed values:** A list of strings.
- **When it applies:** Live for subsequent operations.

### `/experimental`

Turn on features that are still experimental and may change between releases.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/experimental/lsp_ty`

Check Python types with the experimental ty checker as well as Pyright.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/lsp`

Set up the language servers that check code for errors.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/lsp/idle_minutes`

Stop a language server after its repository goes this many minutes without AFT tool use.

- **Default:** `60`.
- **Allowed values:** An integer; the effective value is clamped to `5` through `1440`.
- **When it applies:** Live for subsequent operations.

### `/lsp/idle_shutdown`

Stop language servers that sit idle, to free memory.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/lsp/max_servers`

Set the most language servers that can run at once; AFT stops the least recently used one first.

- **Default:** `8`.
- **Allowed values:** An integer greater than or equal to `0`.
- **When it applies:** Live for subsequent operations.

### `/lsp/worker_rust_analyzers`

Set the most rust-analyzer processes that subagent sessions can run at once.

- **Default:** `2`.
- **Allowed values:** An integer greater than or equal to `0`.
- **When it applies:** Live for subsequent operations.

### `/lsp/servers`

User-defined LSP server map keyed by server id (e.g. { 'terraform-ls': { ... } }).

- **Default:** `{}`.
- **Allowed values:** An object keyed by a name you choose; see the entry settings below.
- **When it applies:** After an AFT module restart.

### `/lsp/servers/extensions`

File extensions this server handles (e.g. ['.tf', '.tfvars']). Optional when overriding a built-in server — the built-in's extensions are inherited.

- **Default:** Not set.
- **Allowed values:** A list of strings.
- **When it applies:** After an AFT module restart.

### `/lsp/servers/binary`

LSP binary command (must be on PATH or absolute path). Optional when overriding a built-in server — the built-in's binary is inherited.

- **Default:** Not set.
- **Allowed values:** A string.
- **When it applies:** After an AFT module restart.

### `/lsp/servers/args`

Extra command-line arguments passed to the LSP binary.

- **Default:** Not set.
- **Allowed values:** A list of strings.
- **When it applies:** After an AFT module restart.

### `/lsp/servers/root_markers`

Workspace root marker files. AFT walks up from each opened file looking for any of these.

- **Default:** Not set.
- **Allowed values:** A list of strings.
- **When it applies:** After an AFT module restart.

### `/lsp/servers/disabled`

Disable this server entirely without removing the config block.

- **Default:** Not set.
- **Allowed values:** `true` or `false`.
- **When it applies:** After an AFT module restart.

### `/lsp/servers/env`

Extra environment variables passed to the LSP server child process.

- **Default:** Not set.
- **Allowed values:** An object keyed by a name you choose; values: A string.
- **When it applies:** After an AFT module restart.

### `/lsp/servers/initialization_options`

JSON text passed as `initializationOptions` in the LSP `initialize` request. Invalid JSON prevents this server from starting.

- **Default:** Not set.
- **Allowed values:** A string.
- **When it applies:** After an AFT module restart.

### `/lsp/disabled`

List the built-in language servers that AFT must not start.

- **Default:** `[]`.
- **Allowed values:** A list of strings.
- **When it applies:** After an AFT module restart.

### `/lsp/python`

Which Python LSP to use. 'auto' stays on Pyright while ty is experimental; select 'ty' explicitly to opt in without fallback.

- **Default:** `"auto"`.
- **Allowed values:** `"pyright"`, `"ty"`, `"auto"`.
- **When it applies:** Live for subsequent operations.

### `/lsp/diagnostics_on_edit`

After each edit, wait for language servers to report errors in the file; off by default.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/lsp/auto_install`

Install the language servers a project needs automatically; when off, you install them yourself.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/lsp/grace_days`

Install only language server versions that were released at least this many days ago.

- **Default:** `7`.
- **Allowed values:** A positive integer.
- **When it applies:** Live for subsequent operations.

### `/lsp/versions`

Pin language servers to exact versions.

- **Default:** `{}`.
- **Allowed values:** An object keyed by a name you choose; values: A string.
- **When it applies:** Live for subsequent operations.

### `/url_fetch_allow_private`

Let agents fetch web pages from private network, loopback and link-local addresses.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/semantic`

Choose the service that powers meaning search, and how AFT connects to it.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/semantic/backend`

Choose the embedding provider for meaning search; the default is Local AI Engine.

- **Default:** `"synapse"` (Local AI Engine) under CortexKit; `"fastembed"` (CPU) in standalone AFT.
- **Allowed values:** `"synapse"` (Local AI Engine), `"fastembed"` (local CPU), `"openai_compatible"` (OpenAI-compatible API), `"ollama"` (Ollama endpoint).
- **When it applies:** After an AFT module restart.

### `/semantic/model`

Choose the embedding model; Local AI Engine uses its default model when none is set. Applies to sessions that start after the change.

- **Default:** Local AI Engine chooses its own model. Other backends receive `all-MiniLM-L6-v2` unless you specify a model. If you select `openai_compatible` or `ollama`, choose a model your provider supports.
- **Allowed values:** A non-empty model identifier.
- **When it applies:** New sessions after the change.

### `/semantic/base_url`

Set the base address of the embedding provider's server; OpenAI-compatible providers need one.

- **Default:** `http://localhost:11434` for `ollama`; otherwise not set. OpenAI-compatible providers require an address.
- **Allowed values:** A non-empty server address.
- **When it applies:** After an AFT module restart.

### `/semantic/api_key_env`

Name the environment variable that holds the API key for the embedding provider.

- **Default:** Not set.
- **Allowed values:** A non-empty environment variable name.
- **When it applies:** After an AFT module restart.

### `/semantic/api_key`

Name the CortexKit vault credential that holds the API key for the embedding provider, as a `{vault:<credential id>}` reference.

- **Default:** Not set.
- **Allowed values:** A vault reference such as `{vault:apikey:voyage}`.
- **When it applies:** Live for subsequent operations.

If the embedding backend or server address changes at the same time, the new reference waits until the next connection so it is not sent to the old provider. AFT reads the key from the vault when it starts and every five minutes after, so the key never sits in a settings file. Standalone plugins have no vault; they use the environment variable setting.

### `/semantic/timeout_ms`

Set the starting time limit, in milliseconds, for each embedding request; AFT raises it for large or slow batches. Applies to sessions that start after the change.

- **Default:** `25000`.
- **Allowed values:** A positive integer; values above `120000` are clamped to `120000`.
- **When it applies:** New sessions after the change.

### `/semantic/query_timeout_ms`

Wait up to this many milliseconds for the embedding of a search query.

- **Default:** `3000`.
- **Allowed values:** A positive integer; the effective value is clamped to `500` through `30000`.
- **When it applies:** Live for subsequent operations.

### `/semantic/query_instruction`

Choose the instruction that AFT sends to the embedding model with each search query.

- **Default:** `"auto"`.
- **Allowed values:** `auto`, `off`, or other non-empty literal instruction text.
- **When it applies:** Live for subsequent operations.

### `/semantic/max_batch_size`

Set the most items that AFT sends to the embedding provider in one batch. Applies to sessions that start after the change.

- **Default:** `64`.
- **Allowed values:** A positive integer; values above `1024` are clamped to `1024`.
- **When it applies:** New sessions after the change.

### `/semantic/max_input_tokens`

Set the most tokens a remote embedding provider gets per item; a change rebuilds the index. Applies to sessions that start after the change.

- **Default:** Not set; AFT keeps its standard chunk limits.
- **Allowed values:** A positive integer.
- **When it applies:** New sessions after the change.

### `/semantic/max_files`

Set the most project files that meaning search indexes. Applies to sessions that start after the change.

- **Default:** `20000`.
- **Allowed values:** A positive integer.
- **When it applies:** New sessions after the change.

### `/search`

Settings for AFT's code search.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/search/rerank`

Reorder the top search results with a ranking model; on with Local AI Engine by default.

- **Default:** On with Local AI Engine under CortexKit; off in standalone AFT.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/search/rerank/backend`

Choose the reranking provider; the default is Local AI Engine.

- **Default:** `"synapse"` (Local AI Engine) under CortexKit; `"off"` in standalone AFT.
- **Allowed values:** `"off"`, `"onnx"` (local model), `"remote"` (remote server), `"synapse"` (Local AI Engine). Project settings can only select `"off"`.
- **When it applies:** Live for subsequent operations.

### `/search/rerank/model`

Choose the reranking model; a remote server needs one, and Local AI Engine uses its default when none is set.

- **Default:** The Local AI Engine's default reranking model for `"synapse"`; `bge-reranker-base` for `"onnx"`; not set for other backends. You must set a model for `"remote"`.
- **Allowed values:** A non-empty model identifier. For `onnx`: `bge-reranker-base`, `bge-reranker-v2-m3`, `jina-reranker-v1-turbo` or `gte-reranker-modernbert-base`.
- **When it applies:** Live for subsequent operations.

### `/search/rerank/endpoint`

Set the base address of the remote reranking server.

- **Default:** Not set; the `remote` backend requires an endpoint.
- **Allowed values:** A non-empty server address.
- **When it applies:** Live for subsequent operations.

### `/search/rerank/api_key_env`

Name the environment variable that holds the API key for the remote reranking server.

- **Default:** Not set.
- **Allowed values:** A non-empty environment variable name.
- **When it applies:** Live for subsequent operations.

### `/search/rerank/api_key`

Name the CortexKit vault credential that holds the API key for the remote reranking server, as a `{vault:<credential id>}` reference.

- **Default:** Not set.
- **Allowed values:** A vault reference such as `{vault:apikey:voyage}`.
- **When it applies:** Live for subsequent operations.

AFT reads the key from the vault when it starts and every five minutes after, so the key never sits in a settings file. Standalone plugins have no vault; they use the environment variable setting.

### `/search/rerank/top_n`

Set how many of the top search results get reordered.

- **Default:** `20`.
- **Allowed values:** A positive integer; the effective value is clamped to `1` through `200`.
- **When it applies:** Live for subsequent operations.

### `/search/rerank/timeout_ms`

Keep the original result order when reranking takes longer than this many milliseconds.

- **Default:** `1500`.
- **Allowed values:** A positive integer; the effective value is clamped to `50` through `15000`.
- **When it applies:** Live for subsequent operations.

### `/auto_update`

In OpenCode, update the AFT plugin automatically when a newer version is published.

- **Default:** `true`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/bridge`

Tune the connection between the agent plugin and AFT.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/bridge/request_timeout_ms`

Fail a request from the plugin to AFT after this many milliseconds; raise it on slow file systems.

- **Default:** `30000`.
- **Allowed values:** An integer greater than or equal to `1000`.
- **When it applies:** Live for subsequent operations.

### `/subc`

Choose how the agent plugin connects to AFT.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/subc/connection_file`

Set the daemon connection file, so the plugin reaches AFT through the daemon instead of starting AFT itself.

- **Default:** Not set; standalone plugins start AFT directly unless their daemon-managed settings supply a connection file.
- **Allowed values:** A string.
- **When it applies:** After an AFT module restart.

### `/subc/client_reaper`

Disconnect from a checkout after its folder goes missing; off by default.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/remote_exec`

Run commands on a remote build server when an agent asks for it.

- **Default:** Uses the member defaults below.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/remote_exec/enabled`

Let agents request commands on a remote build machine. Enable it in user settings for CortexKit sessions on macOS or Linux. A project can turn it off but cannot turn it on.

- **Default:** `false`.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/remote_exec/default_demand`

Choose the remote build runner and its options when a `bash` call requests a remote run with an empty `runon` argument. Omitting `runon` does not use this default.

- **Default:** Not set; an explicit remote run must name its runner.
- **Allowed values:** `linux`, `windows` or `macos`. Linux accepts comma-separated CPU (`Nc`), memory (`Ngb`) and `net` options. Windows accepts memory (`Ngb`) only. macOS accepts no options.
- **When it applies:** After an AFT module restart.

### `/harnesses`

Override settings for one agent app only, such as OpenCode or Pi.

- **Default:** No overrides.
- **Allowed values:** An object keyed by a name you choose; see the entry settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/edit_mode`

Choose how agents read and edit files. Applies to sessions that start after the change. Hashline mode adds content tags to reads and uses patch-based edits.

- **Default:** No override; the base setting applies.
- **Allowed values:** `default` or `hashline`.
- **When it applies:** New sessions after the change.

### `/harnesses/format_on_edit`

Format each file with its language's formatter after an agent edits it; off by default.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/revision_reads`

Let agents read a file as it was at a past Git revision, such as a branch, tag or commit.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/formatter_timeout_secs`

Stop a formatter that runs longer than this many seconds and report formatting as skipped.

- **Default:** No override; the base setting applies.
- **Allowed values:** An integer from `1` through `600`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/harnesses/type_checker_timeout_secs`

Stop a type checker that runs longer than this many seconds; the default is 30.

- **Default:** No override; the base setting applies.
- **Allowed values:** An integer from `1` through `600`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/harnesses/validate_on_edit`

Auto-validate after edits: 'syntax' (tree-sitter parse check) or 'full' (also runs type checker).

- **Default:** No override; the base setting applies.
- **Allowed values:** `"syntax"`, `"full"`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/formatter`

Choose a formatter for each language, instead of AFT's default.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object keyed by language. Values are `biome`, `oxfmt`, `prettier`, `deno`, `ruff`, `black`, `rustfmt`, `goimports`, `gofmt`, `nixfmt` or `none`; `nixfmt` is valid only for the `nix` key.
- **When it applies:** Live for subsequent operations.

### `/harnesses/checker`

Choose a type checker for each language, instead of AFT's default.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object keyed by language. Values are `tsc`, `tsgo`, `biome`, `pyright`, `ruff`, `cargo`, `go`, `staticcheck` or `none`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/configure_warnings_delivery`

Choose how AFT tells you that a formatter, type checker or language server is missing.

- **Default:** No override; the base setting applies.
- **Allowed values:** `"toast"`, `"log"`, `"chat"`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/disabled_tools`

List the AFT tools to turn off; by default, the move and delete tools are off.

- **Default:** No override; the base setting applies.
- **Allowed values:** A list of strings.
- **When it applies:** After an AFT module restart.

### `/harnesses/restrict_to_project_root`

Refuse file changes outside the project folder; off by default.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect`

Set up code health checks for the project.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/enabled`

Let agents run code health checks.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/diagnostics_timeout_ms`

Wait up to this many milliseconds for language servers to report errors during a health check.

- **Default:** No override; the base setting applies.
- **Allowed values:** A positive integer; the effective wait is clamped to `10000` through `600000` ms.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/tier2_pass_timeout_ms`

Stop one deep code scan after this many milliseconds.

- **Default:** No override; the base setting applies.
- **Allowed values:** A positive integer.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/categories`

Choose which kinds of code health checks run.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/categories/diagnostics`

Report errors and warnings from the project's language servers.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/categories/todos`

Find to-do comments in the code.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/categories/dead_code`

Find code that nothing uses.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/categories/unused_exports`

Find exports that no other file uses.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/categories/duplicates`

Find blocks of code that repeat in more than one place.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/categories/cycles`

Find files and modules that depend on each other in a loop.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/categories/complexity`

Find functions that are hard to follow because they are too complex.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/duplicates`

Duplicate suppression config for the duplicates inspect category.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/duplicates/expected_mirrors`

List file pairs that are meant to be copies, so the duplicate check does not report them.

- **Default:** No override; the base setting applies.
- **Allowed values:** A list of objects; see the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/duplicates/expected_mirrors/source`

List file pairs that are meant to be copies, so the duplicate check does not report them.

- **Default:** No override; the base setting applies.
- **Allowed values:** A string.
- **When it applies:** Live for subsequent operations.

### `/harnesses/inspect/duplicates/expected_mirrors/mirror`

List file pairs that are meant to be copies, so the duplicate check does not report them.

- **Default:** No override; the base setting applies.
- **Allowed values:** A string.
- **When it applies:** Live for subsequent operations.

### `/harnesses/git`

Choose how commits that agents make name a co-author.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/git/co_author`

Add a co-author to commits that agents make: off, auto, or a Name <email> that you choose.

- **Default:** No override; the base setting applies.
- **Allowed values:** `off`, `auto`, or a string in the form `Name <email>`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/pi`

Settings that apply only to the Pi and OMP agent apps.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/pi/tool_presentation`

In Pi and OMP, choose whether AFT tools show at the top level or where the host puts them.

- **Default:** No override; the base setting applies.
- **Allowed values:** `top_level` or `host_default`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/pi/external_access_ask`

In Pi, ask before an AFT tool reaches a path outside the project.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash`

Control how agents run shell commands and how AFT handles their output.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/changed_files`

After each shell command, report the project files that the command changed.

- **Default:** No override; the base setting applies.
- **Allowed values:** `"off"`, `"list"`, `"diff"`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/enabled`

Let agents run shell commands; when off, AFT refuses every shell command.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/rewrite`

Rewrite common bash commands (cat, grep, find, sed, ls) into AFT tool calls for faster, formatted output.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/compress`

Shorten the output of common build, test and Git commands so agents read less noise.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/background`

Let agents run long shell commands in the background. Applies to sessions that start after the change.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** New sessions after the change.

### `/harnesses/bash/host_fallback`

When AFT's command service is down, run shell commands directly on this machine after you approve each one.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/subagent_background`

Let subagents run shell commands in the background.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/detach_on_user_message`

Stop waiting on a long shell command when you send a new message. Applies to sessions that start after the change.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** New sessions after the change.

### `/harnesses/bash/db_schema_hints`

Add a database schema hint when a command fails on a missing SQLite table or column. These SQLite hints are available on macOS and Linux, not Windows.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/foreground_wait_window_ms`

Move a shell command to the background after it runs for this many milliseconds.

- **Default:** No override; the base setting applies.
- **Allowed values:** A positive integer; values below `5000` are clamped to `5000`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/watch_sync_max_ms`

Set the longest time, in milliseconds, that one wait on a background command can block the agent.

- **Default:** No override; the base setting applies.
- **Allowed values:** A positive integer; the effective value is clamped to `1000` through `1800000`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/worker_wait_max_ms`

Set the longest time, in milliseconds, that a subagent waits on one command before it gets control back.

- **Default:** No override; the base setting applies.
- **Allowed values:** An integer of at least `60000`; lower values are a configuration error, and very large values are capped to leave a transport reply margin.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/linux_scope`

On Linux, group each shell command's processes so AFT can limit and stop them together. The setting has no effect on macOS or Windows.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/linux_scope_max_runtime_secs`

On Linux, stop a shell command that runs longer than this many seconds unless it sets its own time limit. The setting has no effect on macOS or Windows.

- **Default:** No override; the base setting applies.
- **Allowed values:** An integer from `1` through `4294967295`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/memory_limit_mib`

Limit the total memory, in MiB, that local shell commands can use; off by default.

- **Default:** No override; the base setting applies.
- **Allowed values:** An integer from `1` through `4294967295`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/disclaim_privacy`

On macOS, stop agent shell commands from using the privacy access that macOS gave the app; other systems ignore this setting.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/env`

Set environment variables for every local shell command that agents run.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object mapping environment variable names to string values. Names that can hijack startup, lookup roots, interpreters, Git, AFT or a build worker are refused.
- **When it applies:** Live for subsequent operations.

### `/harnesses/bash/runon_env`

Choose which variables set in bash.env also go to commands on the remote build server.

- **Default:** No override; the base setting applies.
- **Allowed values:** A list of strings.
- **When it applies:** Live for subsequent operations.

### `/harnesses/shell`

Set up the environment that shell commands start with.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/shell/env_provider`

Load each project's environment variables before shell commands run; off by default.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/shell/env_provider/kind`

`mise` (runs `mise env --json`), `direnv` (runs `direnv export json`; not supported on Windows) or `custom`.

- **Default:** No override; the base setting applies.
- **Allowed values:** `"mise"`, `"direnv"`, `"custom"`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/shell/env_provider/command`

Set the command that prints the project's environment; a custom loader needs one.

- **Default:** No override; the base setting applies.
- **Allowed values:** A non-empty argument list of strings without NUL bytes; the first argument is the program.
- **When it applies:** Live for subsequent operations.

### `/harnesses/shell/env_provider/timeout_ms`

Stop the environment loader after this many milliseconds.

- **Default:** No override; the base setting applies.
- **Allowed values:** An integer from `100` through `10000`, inclusive.
- **When it applies:** Live for subsequent operations.

### `/harnesses/shell/env_provider/watch`

List the files whose changes make a custom loader run again.

- **Default:** No override; the base setting applies.
- **Allowed values:** A list of strings.
- **When it applies:** Live for subsequent operations.

### `/harnesses/url_fetch_allow_private`

Let agents fetch web pages from private network, loopback and link-local addresses.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/search`

Settings for AFT's code search.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/search/rerank`

Reorder the top search results with a ranking model; on with Local AI Engine by default.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/search/rerank/backend`

Choose the reranking provider; the default is Local AI Engine.

- **Default:** No override; the base setting applies.
- **Allowed values:** `"off"`, `"onnx"` (local model), `"remote"` (remote server), `"synapse"` (Local AI Engine). Project settings can only select `"off"`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/search/rerank/model`

Choose the reranking model; a remote server needs one, and Local AI Engine uses its default when none is set.

- **Default:** No override; the base setting applies.
- **Allowed values:** A non-empty model identifier. For `onnx`: `bge-reranker-base`, `bge-reranker-v2-m3`, `jina-reranker-v1-turbo` or `gte-reranker-modernbert-base`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/search/rerank/endpoint`

Set the base address of the remote reranking server.

- **Default:** No override; the base setting applies.
- **Allowed values:** A non-empty server address.
- **When it applies:** Live for subsequent operations.

### `/harnesses/search/rerank/api_key_env`

Name the environment variable that holds the API key for the remote reranking server.

- **Default:** No override; the base setting applies.
- **Allowed values:** A non-empty environment variable name.
- **When it applies:** Live for subsequent operations.

### `/harnesses/search/rerank/api_key`

Name the CortexKit vault credential that holds the API key for the remote reranking server, as a `{vault:<credential id>}` reference.

- **Default:** No override; the base setting applies.
- **Allowed values:** A vault reference such as `{vault:apikey:voyage}`.
- **When it applies:** Live for subsequent operations.

AFT reads the key from the vault when it starts and every five minutes after, so the key never sits in a settings file. Standalone plugins have no vault; they use the environment variable setting.

### `/harnesses/search/rerank/top_n`

Set how many of the top search results get reordered.

- **Default:** No override; the base setting applies.
- **Allowed values:** A positive integer; the effective value is clamped to `1` through `200`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/search/rerank/timeout_ms`

Keep the original result order when reranking takes longer than this many milliseconds.

- **Default:** No override; the base setting applies.
- **Allowed values:** A positive integer; the effective value is clamped to `50` through `15000`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/github`

Choose what agents can do on GitHub.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/github/read`

Enable structured `issue://` and `pr://` reads. Setting `github.write` to `true` also enables these reads so agents can see each comment's numbered position in the discussion and refer to it when editing.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** After an AFT module restart.

### `/harnesses/github/write`

Let agents post and edit comments on issues and pull requests, which also lets them read these.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** After an AFT module restart.

### `/harnesses/sandbox`

Choose how strictly AFT limits what agent shell commands can read and write.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/sandbox/write_allow`

List more absolute folders that sandboxed commands may write to.

- **Default:** No override; the base setting applies.
- **Allowed values:** A list of strings.
- **When it applies:** Live for subsequent operations.

### `/harnesses/sandbox/read_deny`

List more absolute paths that sandboxed commands may not read.

- **Default:** No override; the base setting applies.
- **Allowed values:** A list of strings.
- **When it applies:** Live for subsequent operations.

### `/harnesses/lsp`

Set up the language servers that check code for errors.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/lsp/diagnostics_on_edit`

After each edit, wait for language servers to report errors in the file; off by default.

- **Default:** No override; the base setting applies.
- **Allowed values:** `true` or `false`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/semantic`

Choose the service that powers meaning search, and how AFT connects to it.

- **Default:** No override; the base setting applies.
- **Allowed values:** An object with the member settings below.
- **When it applies:** Live for subsequent operations.

### `/harnesses/semantic/query_timeout_ms`

Wait up to this many milliseconds for the embedding of a search query.

- **Default:** No override; the base setting applies.
- **Allowed values:** A positive integer; the effective value is clamped to `500` through `30000`.
- **When it applies:** Live for subsequent operations.

### `/harnesses/semantic/query_instruction`

Choose the instruction that AFT sends to the embedding model with each search query.

- **Default:** No override; the base setting applies.
- **Allowed values:** `auto`, `off`, or other non-empty literal instruction text.
- **When it applies:** Live for subsequent operations.

## Commands

AFT adds no `ck` subcommands of its own. CortexKit's standard `ck health aft`, `ck doctor` and `ck module logs aft` commands work with the module. The following commands are available through `npx @cortexkit/aft@latest`; where noted, the installed native program accepts the equivalent `aft` command.

Add `--help` to a command to see its options. For example, run `npx @cortexkit/aft@latest doctor filters trust --help` or `aft cache --help`.

### Setup

- `npx @cortexkit/aft@latest setup` detects hosts, registers AFT and configures features interactively. The native `aft setup` modes below configure features but do not register plugins.
- `aft setup --plan` prints each feature, its default, your value and its current state as JSON.
- `aft setup --answers <file|->` applies a versioned JSON answers document; omitted features keep their current settings.
- `aft setup --yes` saves proposed defaults for settings not already present.
- Add `--harness opencode`, `--harness pi` or `--harness omp` to target one host.

### Doctor

- `npx @cortexkit/aft@latest doctor` performs the read-only health check and exits non-zero when something needs attention.
- `npx @cortexkit/aft@latest doctor --fix` proposes supported repairs, including missing plugin registration or program downloads, compatible plugin updates, retired configuration keys and local model runtime repair. It asks before changing state.
- `npx @cortexkit/aft@latest doctor --reconfigure` reruns the feature wizard.
- `npx @cortexkit/aft@latest doctor lsp <file>` shows which language servers apply to a file, how their programs and project roots resolve, and why startup or diagnostics failed.
- `npx @cortexkit/aft@latest doctor filters [--show <name>]` lists command-output filters and shows whether the current project's filters are trusted. Use `--show` to read a filter's source.
- `npx @cortexkit/aft@latest doctor filters trust` trusts the current project's filters so AFT can use them. Add `--list` to see trusted projects without changing trust. Use `npx @cortexkit/aft@latest doctor filters untrust` to remove that trust.
- `npx @cortexkit/aft@latest doctor reset-build-breaker --root <root> --domain <domain> --fingerprint <fingerprint>` lifts the pause on an index build suspended after repeated failures. Use the values reported by `doctor` to select the suspension.
- `npx @cortexkit/aft@latest doctor --clear` lets you choose which caches to clear: plugin packages, language-server downloads, or older AFT binaries.
- `npx @cortexkit/aft@latest doctor --force` runs the health check and clears the plugin cache without changing plugin registration.
- `npx @cortexkit/aft@latest doctor --issue` creates a sanitized diagnostic report for review and submits it only after confirmation.
- `npx @cortexkit/aft@latest doctor --profile [<seconds>]` profiles a running AFT service. Pass `--memory` for memory use or `--writes` for disk writes. CPU sampling is available on Linux and macOS, not Windows. The native form is `aft profile`, which takes `--seconds` instead of a positional duration.

### Backup and cache maintenance

- `npx @cortexkit/aft@latest backups purge [--path <file-or-dir>] [--session <id>] [--harness <name>] [--yes] [--json]` selects undo backups by path, by session, or by both. The native form is `aft backups purge` with the same options. At least one of `--path` or `--session` is required. Without `--yes`, it only reports what would be removed; `--json` emits the report as JSON.
- `npx @cortexkit/aft@latest cache prune-legacy [--yes]` selects index folders used before AFT 0.64. The native form is `aft cache prune-legacy [--yes]`. Without `--yes`, it is a dry run. It preserves current data, downloaded models, settings and backups.

## Troubleshooting

`ck doctor` reports AFT's configuration, logs and free disk space. When it finds retired settings in the user settings file, it can offer the migration as a fix. For a standalone plugin install, `npx @cortexkit/aft@latest doctor` remains the fuller check of hosts, plugin registration, binary and other caches, configuration, model runtime, storage and logs. Use `ck module logs aft` for module logs.

### AFT tools are missing

With CortexKit, run `ck health aft` to confirm that the module is running and healthy; no separate host plugin is required. With a standalone install, confirm registration with `npx @cortexkit/aft@latest doctor`, then rerun `setup` or use `doctor --fix`. In either case, check `disabled_tools` and the active `harnesses` override. Start a new session after registration or settings changes that require one. The Pi and OMP hosts do not provide `apply_patch` or `glob`.

### Search or call-graph results are unavailable

A search or call-graph reply names an index that is off or still building rather than returning an empty result. For a standalone install, `npx @cortexkit/aft@latest doctor` shows `indexes.trigram`, `indexes.semantic` and `indexes.callgraph`. Text search can fall back to a filesystem scan. For a local model runtime problem in a standalone install, `doctor --fix` can clear a mismatched managed runtime so it downloads again.

### A file has no language-server diagnostics

Run `npx @cortexkit/aft@latest doctor lsp <file>`. Install the reported program or enable `lsp.auto_install`, and check `lsp.disabled`, `lsp.servers` and the workspace root markers. An empty diagnostic list alone does not prove that a server started.

### A setting change has no effect

Check the setting's “when it applies” line. Start a new session for new-session settings and restart AFT for module-restart settings. Also check which user, project and active `harnesses` values supply the effective setting; a project cannot loosen a user-only or one-way security control.

### A sandboxed command is refused

Read the refusal and the effective `sandbox.profile`. On Windows, `strict` is unavailable; on Linux, strict requires suitable Landlock support. Add an absolute user-owned grant with `sandbox.write_allow` when a strict command legitimately needs another writable folder. Selecting a less restrictive profile reduces protection and should be a deliberate user-settings change.

### Undo history or old indexes consume too much space

Use `backups purge` without `--yes` to preview selected undo backups, then rerun with `--yes` to remove them. Use `cache prune-legacy` without `--yes` to preview pre-0.64 index folders. For other cached downloads and indexes, use `doctor --clear` and choose exactly what to remove.

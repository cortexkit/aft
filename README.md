<h1 align="center">AFT</h1>

<p align="center">
  <strong>Give your agent a proper IDE and OS.</strong><br>
  The sensorimotor cortex for coding agents. <br>
</p>

<!-- BANNER: replace with the new cortex/family banner (see banner prompts). Path is repo-relative for the final location. -->
<p align="center">
  <img src="assets/aft_banner.jpg" alt="AFT, the sensorimotor cortex for coding agents" width="80%">
</p>

<p align="center">
  <a href="https://crates.io/crates/agent-file-tools"><img src="https://img.shields.io/crates/v/agent-file-tools?label=crate&color=blue&style=flat-square" alt="crates.io"></a>
  <a href="https://www.npmjs.com/package/@cortexkit/aft"><img src="https://img.shields.io/npm/v/@cortexkit/aft?label=cli&color=blue&style=flat-square" alt="npm @cortexkit/aft"></a>
  <a href="https://www.npmjs.com/package/@cortexkit/aft-opencode"><img src="https://img.shields.io/npm/v/@cortexkit/aft-opencode?label=opencode&color=blue&style=flat-square" alt="npm @cortexkit/aft-opencode"></a>
  <a href="https://www.npmjs.com/package/@cortexkit/aft-pi"><img src="https://img.shields.io/npm/v/@cortexkit/aft-pi?label=pi&color=blue&style=flat-square" alt="npm @cortexkit/aft-pi"></a>
  <a href="https://discord.gg/DSa65w8wuf"><img src="https://img.shields.io/discord/1488852091056295957?style=flat-square&logo=discord&logoColor=white&label=Discord&color=5865F2" alt="Discord"></a>
  <a href="https://github.com/cortexkit/aft/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-MIT-green?style=flat-square" alt="MIT License"></a>
</p>

<p align="center">
  <a href="#what-is-aft">What is AFT?</a> ·
  <a href="#quick-start">Quick Start</a> ·
  <a href="#uninstall">Uninstall</a> ·
  <a href="#part-of-cortexkit">CortexKit</a> ·
  <a href="#-sensory-cortex-perceive">Sensory</a> ·
  <a href="#-motor-cortex-act">Motor</a> ·
  <a href="#-brainstem-keep-it-alive">Brainstem</a> ·
  <a href="#architecture">Architecture</a> ·
  <a href="https://discord.gg/DSa65w8wuf">💬 Discord</a>
</p>

---

## What is AFT?

You give yourself the best tools for the job: an IDE that shows you the whole codebase at a glance, the fastest terminal you can find, an operating system that runs a dozen things at once so you never wait on a single task to finish.

Then you hand your agent `read`, `edit`, and raw `bash`, and wonder why it burns tokens on whole-file reads and breaks edits the moment a line moves.

AFT gives it the real thing. It sits between an agent's reasoning and your codebase as a **sensorimotor cortex**, the part of the brain wired to perception and action:

- **Sensory cortex: perceive.** Outline a file, zoom into one symbol, search by meaning, follow a call graph. The agent sees *structure* instead of scrolling text.
- **Motor cortex: act.** Edit a function by name, refactor across the workspace, organize imports. Every change is parsed, validated, formatted, and backed up by the binary.
- **Brainstem: stay alive.** Background bash tasks, PTY sessions, and compressed output keep the agent's environment running without it having to think about it. On-demand health checks and an undo stack keep the codebase healthy and recoverable when something does go wrong.

Sensory and motor make the **IDE**; the brainstem is the **OS**. Your agent gets both.

**Increase productivity. Decrease token usage.**

AFT ships as a Rust binary with thin adapters for [OpenCode](https://opencode.ai), [Pi](https://github.com/badlogic/pi-mono/tree/main/packages/coding-agent), and [OMP (oh-my-pi)](https://omp.sh). It **hoists the host's built-in tool slots** (the agent keeps calling `read`, `write`, `edit`, `bash`, `grep`, but now they're backed by tree-sitter parsing, indexed search, output compression, and symbol-aware operations) and adds an `aft_` family on top.

### Supported harnesses

| Harness | Support | Plugin | Configuration knobs |
|---|---|---|---|
| **[OpenCode](https://opencode.ai)** | Native adapter | `@cortexkit/aft-opencode` | `disabled_tools`, `indexes`, `edit_mode` |
| **[Pi](https://github.com/badlogic/pi-mono)** | Native extension | `@cortexkit/aft-pi` | `disabled_tools`, `indexes`, `edit_mode` |
| **[OMP (oh-my-pi)](https://omp.sh)** | Supported via the Pi plugin | `@cortexkit/aft-pi` | `pi.tool_presentation` (`"top_level"` default, `"host_default"`), `disabled_tools` |

---

## Quick start

```bash
npx @cortexkit/aft@latest setup
```

Auto-detects which harnesses you have installed and configures each one. On the next session start, the `aft` binary downloads if needed and all tools come online. Target a specific harness with `--harness opencode`, `--harness pi`, or `--harness omp`.

**What setup does to each host:**

- **OpenCode**: replaces built-in `read`, `write`, `edit`, and `apply_patch` with AFT-backed versions, and adds the `aft_` family on top.
- **Pi**: replaces built-in `read`, `write`, `edit`, and `grep`, and adds the `aft_` family on top.
- **OMP (oh-my-pi)**: supported via the Pi plugin (`@cortexkit/aft-pi`). Registers tools top-level by default via `pi.tool_presentation: "top_level"` (`loadMode: "essential"`), folding per-tool guidance into descriptions; set `pi.tool_presentation: "host_default"` to opt into OMP's `xd://` device mounting model. Every AFT tool registers unless listed in `disabled_tools`.

See the [CLI reference](docs/cli.md) for `doctor`, `doctor --fix`, `doctor lsp`, and cache-management commands.

## Manual install

If you'd rather not let setup edit your config (for example, when Home Manager manages it), register the plugin yourself. Only the plugin entry is required; the rest is optional.

**OpenCode 1.x.** Add the plugin to the top-level `"plugin"` array in `~/.config/opencode/opencode.jsonc` (or `opencode.json`; `OPENCODE_CONFIG_DIR` changes the directory). Add the same entry to `tui.jsonc` (or `tui.json`) in that directory to get AFT's sidebar.

```jsonc
{
  "plugin": ["@cortexkit/aft-opencode@0.73.3"]
}
```

Use the version you want. Setup pins the version of the CLI that ran it.

**OpenCode 2.** The key is `"plugins"`, and no TUI entry is needed. Setup also adds `-opencode.tool.shell` and `-opencode.tool.patch`, so the host's own shell and patch tools don't run beside AFT's `bash` and `apply_patch`. Leave them out if you turn off those AFT tools with `disabled_tools`.

```jsonc
{
  "plugins": ["@cortexkit/aft-opencode@0.73.3", "-opencode.tool.shell", "-opencode.tool.patch"]
}
```

**Pi.** Run `pi install npm:@cortexkit/aft-pi`. It adds `npm:@cortexkit/aft-pi` to the package list in `~/.pi/agent/settings.json` (`PI_CODING_AGENT_DIR` changes the directory). If you manage that file yourself, add the entry there.

**OMP.** Run `omp plugin install @cortexkit/aft-pi`.

**The `aft` binary.** On first start, the plugin looks for the binary in this order: `AFT_BINARY_PATH`, its cache (`~/.cache/aft/bin/v<version>/`, moved by `XDG_CACHE_HOME` or `AFT_CACHE_DIR`), the npm platform package, `PATH`, and `~/.cargo/bin`. If none is found, it downloads the binary from the GitHub release into the cache. To use your own build (for example from Nix), set `AFT_BINARY_PATH` to it. Its version must match the plugin's; AFT stops with an error for a different version instead of falling back.

**Settings (optional).** AFT reads `~/.config/cortexkit/aft.jsonc` (on Windows `%APPDATA%\cortexkit\aft.jsonc`) and, per project, `<project>/.cortexkit/aft.jsonc`. Setup adds a `$schema` line and saves your answers to its feature questions there; without setup, AFT uses its defaults. See [Configuration](docs/config.md).

Run `npx @cortexkit/aft@0.73.3 doctor` afterwards (the same version as the plugin) to check the result.

## Uninstall

1. Stop or finish running AFT background tasks. If you want to review what removal leaves behind first, run `npx @cortexkit/aft@latest doctor`; it prints an **If you remove AFT** section with last-seven-day usage, running tasks that would orphan, and undo history that would become unreachable.
2. Remove the harness registration:
   - **OpenCode:** In `~/.config/opencode/opencode.jsonc` (or `opencode.json`; `OPENCODE_CONFIG_DIR` can override the directory), remove the `@cortexkit/aft-opencode` entry (setup writes it pinned to a version, such as `"@cortexkit/aft-opencode@0.58.0"`) from the top-level `"plugin"` array. If setup added the same entry to `tui.jsonc` or `tui.json`, remove it there too.
   - **Pi:** Run `pi remove npm:@cortexkit/aft-pi` (`pi uninstall` is an alias). This removes AFT from Pi's package list in `~/.pi/agent/settings.json` (`PI_CODING_AGENT_DIR` can override the directory).

   AFT has no uninstall CLI verb. `npx @cortexkit/aft@latest doctor --clear` only clears selected caches; it does not remove registration, config, or shared storage.
3. Delete the AFT config files and data directories described in [Configuration — uninstall paths](docs/config.md#uninstall-paths).

---

## Part of CortexKit

A brain isn't one organ. Neither is a capable coding agent.

**CortexKit** is a family of plugins, each modeled on a different region of the brain. Install one and your agent gets sharper. Install all three and it has a brain.

| Plugin | Region | What it does |
|---|---|---|
| **[Magic Context](https://github.com/cortexkit/magic-context)** | Hippocampus & medial temporal lobe | Self-managing context and long-term memory. Compresses history with no compaction pauses, and forms, consolidates, and recalls project knowledge across sessions. |
| **AFT** *(you are here)* | Sensorimotor cortex | Perceives code structure and acts on it precisely. |
| **Alfonso** *(coming soon)* | Prefrontal cortex | Executive control. Plans, decomposes work, chooses agents and models, delegates, monitors progress, and decides when to ask, verify, and commit. |

AFT is **1 of the 3 plugins you'll ever need.** It perceives and acts; Magic Context remembers; Alfonso decides.

---

## 🧠 Sensory cortex: perceive

*The IDE's eyes.* How the agent *sees* your codebase: structure, meaning, and relationships instead of a wall of text.

- **`aft_outline`**: every symbol in a file, directory, or remote URL, with its kind, name, line range, visibility, and nested members; when `github.read` is on, it also indexes GitHub issue and PR discussions. One call instead of reading the whole file.
- **`aft_zoom`**: inspect a specific function, class, or type; pass `callgraph: true` to add annotations for what it calls and what calls it, or use a GitHub discussion ordinal when `github.read` is on.
- **`aft_search`**: find code by *meaning* when grep keywords fall short. Hybrid semantic + lexical retrieval over an indexed codebase, with local, OpenAI-compatible, or Ollama embedding backends.
- **`aft_callgraph`**: follow callers, callees, data flow, impact analysis, and the shortest call path between two symbols across the workspace.
- **`aft_inspect`**: a one-call codebase-health report covering LSP errors and warnings, TODOs, metrics, dead code, unused exports, and duplicates. The Problems and inspections panels an IDE keeps open, on demand.
- **`grep` / `glob`**: trigram-indexed regex search and file discovery, built in the background, persisted to disk, and kept fresh by a file watcher.

When a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; absence of that line means the list is complete.

---

## ✋ Motor cortex: act

*The IDE's hands.* How the agent *changes* your codebase: at the level of symbols, not line numbers. Every mutation is parsed, formatted, and backed up before it touches disk.

- **`edit`**: find/replace with fuzzy matching, or replace a named symbol directly. Batch edits, multi-file transactions, and glob replace across matching files.
- **`write`**: write a file with auto-created directories, backup, formatting, and optional inline diagnostics.
- **`apply_patch`**: multi-file `*** Begin Patch` format with atomic rollback.
- **`ast_grep_search` / `ast_grep_replace`**: structural search and replace using AST patterns with meta-variables.

---

## ⚙️ Brainstem: keep it alive

*The OS.* The autonomic layer. Long-running work, noisy output, and recovery, handled without the agent's attention.

- **`bash`**: unified shell execution with command rewriting (`cat`→`read`, `grep`→grep tool), per-command output compression, and tree-sitter permission scanning (OpenCode).
- **Background tasks**: spawn detached work with `background: true`, inspect with `bash_status`, kill with `bash_kill`, and block or watch for output with `bash_watch`. Tasks and their completions survive restarts.
- **Output compression**: multi-tier compression turns firehose CLI output (test runners, installers, `docker ps`, `kubectl`) into the few lines that actually matter, keeping errors and summaries while dropping the noise.
- **PTY**: real interactive terminal sessions for REPLs and terminal apps (python, node, vim, even a nested agent). Drive them with `bash_write`, inspect rendered screen state with `bash_status`.
- **`aft_safety`**: per-file undo stack, named checkpoints, and restore. Every edit is backed up to disk and survives bridge and host restarts.

---

## Benchmarks

A full, reproducible benchmark suite is in progress: search latency, retrieval quality, bash-output token reduction, and end-to-end agent task success against other code-context plugins. We'll publish numbers here once the methodology is locked and the harnesses are reproducible from a clean checkout.

_Coming soon._

---

## Supported languages

| Language | Outline | Edit | AST | Semantic | Imports | Refactor |
|----------|---------|------|-----|----------|---------|---------|
| TypeScript / TSX | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| JavaScript / JSX | ✓ | ✓ | ✓ | ✓ | ✓ | ✓ |
| Python | ✓ | ✓ | ✓ | ✓ | ✓ | partial |
| Rust | ✓ | ✓ | ✓ | ✓ | ✓ | |
| Go | ✓ | ✓ | ✓ | ✓ | ✓ | |
| C / C++ / C# | ✓ | ✓ | ✓ | ✓ | ✓ | |
| CUDA (`.cu`, `.cuh`) | ✓ | ✓ | ✓ | ✓ | ✓ | |
| Metal (`.metal`) | ✓ | ✓ | ✓ | ✓ | ✓ | |
| Java / Kotlin | ✓ | ✓ | ✓ | ✓ | ✓ | |
| Scala | ✓ | ✓ | | ✓ | ✓ | |
| Swift | ✓ | ✓ | ✓ | ✓ | ✓ | |
| Ruby | ✓ | ✓ | ✓ | ✓ | ✓ | |
| PHP | ✓ | ✓ | ✓ | ✓ | ✓ | |
| Lua / Perl | ✓ | ✓ | ✓ | ✓ | ✓ | |
| SystemVerilog / Verilog | ✓* | | | | | |
| Zig | ✓ | ✓ | ✓ | ✓ | | |
| Bash | ✓ | ✓ | | ✓ | | |
| HTML / Markdown (incl. Quarto / R-Markdown) | ✓ | ✓ | | | | |
| YAML (incl. Kubernetes) | ✓ | ✓ | | ✓ | | |
| JSON | ✓ | ✓ | ✓ | | | |
| TOML | ✓ | ✓ | | ✓ | | |
| Nix | ✓ | ✓ | ✓ | ✓ | | |
| Solidity | ✓ | ✓ | ✓ | ✓ | ✓ | |
| Pascal | ✓ | ✓ | ✓ | ✓ | | |
| R | ✓ | ✓ | ✓ | ✓ | | |
| Groovy (incl. Gradle / Jenkinsfile / Spock) | ✓ | ✓ | ✓ | ✓ | | |
| Objective-C (`.m`, `.mm`) | ✓ | ✓ | ✓ | ✓ | | |
| Vue | ✓ | ✓ | ✓ | ✓ | ✓ | |

\* SystemVerilog outline and zoom need the `wasm-grammars` build feature. AFT downloads the grammar on first use. `.v` and `.vh` count only when parsing finds a design unit with no top-level error. See [Downloadable grammars](docs/grammars.md).

Plain `read`/`edit`/`write` and trigram-indexed `grep`/`glob` work with text regardless of language. **AST** is structural `ast_grep_search`/`ast_grep_replace`. **Semantic** is `aft_search` embedding coverage. **Refactor** is symbol move plus function extract and inline; *partial* means extract and inline only, without cross-file move.

Objective-C `.h` headers continue to use the C grammar in v1, so Objective-C interfaces declared only in headers may outline imperfectly compared with `.m`/`.mm` implementation files.

Metal uses the C++ grammar because there is no maintained tree-sitter-metal grammar; covered shader qualifiers still produce ordinary function symbols. CUDA uses the dedicated tree-sitter-cuda grammar so kernel launches remain call expressions, and `__global__` definitions render as `kernel` symbols. TOML is structural for outline, zoom, and semantic chunking, but is intentionally absent from AST pattern tools because its key grammar does not accept ast-grep's identifier metavariable sentinels. Nix supports outline, zoom, AST search/replace, and semantic chunking, but its Imports and Refactor columns are intentionally blank and it contributes no call-graph edges: bindings are not declarations; standalone bindings and `inherit` clauses use contextual patterns, while complete Nix expressions use the normal AST pattern path. `$NAME` metavariables are rewritten to `_NAME`, so an identifier of `_` followed by an all-uppercase name (`_FOO`) is read as a metavariable, while `_module.args`, `_Foo`, and `__functor` stay literal.

Indexes honor `.gitignore` and an optional `.aftignore` (same syntax) for paths git can't exclude, such as submodules. Naming a file explicitly in `grep` searches it even when ignored, matching ripgrep.

---

## Architecture

AFT is a Rust binary driven by thin adapter packages per harness. The binary speaks a simple JSON-over-stdio request/response protocol. One process per project root stays alive for the project's lifetime, shared across sessions on that root, keeping parse trees warm while each session keeps its own isolated undo history.

```
   ┌─────────────┐    ┌─────────────┐    ┌─────────────┐
   │  OpenCode   │    │     Pi      │    │  Future…    │
   │   agent     │    │   agent     │    │  (MCP, …)   │
   └──────┬──────┘    └──────┬──────┘    └──────┬──────┘
           │ tool calls       │ tool calls       │
           ▼                  ▼                  ▼
   ┌──────────────┐   ┌──────────────┐   ┌──────────────┐
   │ aft-opencode │   │   aft-pi     │   │     …        │  ← thin adapters per harness
   │  (TS plugin) │   │  (TS plugin) │   │              │    Hoist tools, manage
   └──────┬───────┘   └──────┬───────┘   └──────┬───────┘    BridgePool, resolve binary
           │                  │                  │
           └──────────────────┴──────────────────┘
                              │
                              │ JSON-over-stdio
                              ▼
                   ┌────────────────────────┐
                   │     aft binary         │  ← shared core
                   │       (Rust)           │
                   ├────────────────────────┤
                   │ • tree-sitter (30 lang)│
                   │ • symbols & call graph │
                   │ • diff/format/backup   │
                   │ • LSP client           │
                   │ • trigram index        │
                   │ • semantic index       │
                   └────────────────────────┘
```

Per-harness adapters **hoist** the host's built-in tool slots and register AFT-only tools, **manage a BridgePool** (one persistent `aft` process per project root, shared across sessions), **resolve the binary** (cache → npm platform package → PATH → cargo install → GitHub release), and **translate** between the host's plugin API and AFT's protocol.

AFT data lives under a shared CortexKit storage root (`~/.local/share/cortexkit/aft/`). Backups, search indexes, and downloaded LSP servers persist there across sessions.

See [ARCHITECTURE.md](ARCHITECTURE.md) for the full layer map and the [tool reference](docs/tools.md) for every tool.

---

## Configuration

AFT works out of the box; everything below is optional. Configure it via `aft.jsonc` at the user or project level: disabled tools, semantic-search backend, LSP servers, bash compression, and more.

To take tools away from agents, list them in `disabled_tools`. To keep AFT from indexing a project, set `indexes.trigram`, `indexes.semantic` and `indexes.callgraph` to `false` in `<project>/.cortexkit/aft.jsonc`. The old top-level `"enabled"` key is retired and no longer turns AFT off.

| Key | Purpose |
| --- | --- |
| `inspect.duplicates.expected_mirrors` | Array of `{"source": globA, "mirror": globB}` objects for intentional copies. Matching duplicate groups are suppressed but counted in `aft_inspect` output. |

See the [configuration reference](docs/config.md) for the full schema, and the [CLI reference](docs/cli.md) for `setup`, `doctor`, and cache commands.

---

## Development

AFT is a monorepo: Bun workspaces for TypeScript, a cargo workspace for Rust.

**Requirements:** Bun ≥ 1.0, Rust stable toolchain (1.92+ — the locked oxc 0.126 dependency family requires rustc 1.92).

From-source builds use the platform's native C/C++ build tools for the built-in
Tree-sitter grammars. The default build, including `cargo install agent-file-tools`,
does **not** require CMake and does not include downloaded-grammar support.
To include the Pulley-interpreted downloaded grammars used by released binaries,
build with `--features wasm-grammars` (for example,
`cargo install agent-file-tools --features wasm-grammars`). That optional feature
also requires **CMake 3.18 or later** on `PATH` while building; installed binaries
do not need CMake at runtime. Check the prerequisite with
`bash scripts/check-cmake.sh` before building with the feature.

```sh
bun install            # JS dependencies
cargo build --release  # Rust binary
bun run build          # TypeScript plugins

bun run test           # TypeScript tests
cargo test             # Rust tests

bun run lint           # biome check
bun run format         # biome format + cargo fmt
```

**Build cache:** Cargo's dev and test profiles use incremental compilation by
default, which cuts warm rebuild times roughly threefold. The release profile
leaves it off. GitHub CI sets `CARGO_INCREMENTAL=0` for one-shot builds because
[sccache](https://github.com/mozilla/sccache) cannot cache incremental crates.

You can use sccache locally to cache non-incremental crates across checkouts or
git worktrees:

```sh
brew install sccache            # or: cargo install sccache
export RUSTC_WRAPPER=sccache    # add to your shell rc
```

The wrapper is opt-in so checkouts without sccache, including Docker-based
cross-compile release builds, do not require it. If you prefer shared caching
over incremental dev or test rebuilds, set `CARGO_INCREMENTAL=0` for that build.

**Project layout:**

```
opencode-aft/
├── crates/
│   └── aft/              # Rust binary, shared core (tree-sitter, search, LSP, etc.)
├── packages/
│   ├── aft-cli/          # Unified CLI (@cortexkit/aft), setup/doctor across all harnesses
│   ├── opencode-plugin/  # OpenCode adapter (@cortexkit/aft-opencode)
│   ├── pi-plugin/        # Pi adapter (@cortexkit/aft-pi)
│   └── npm/              # Platform-specific binary packages
└── scripts/              # Release + version-sync tooling
```

---

## Contributing

Open an issue first and let a maintainer agree the design; a pull request is reviewable once its linked issue carries the `design-approved` label. See [Design first](CONTRIBUTING.md#design-first) — typo-class fixes are exempt.

Adding a command means implementing it in Rust (`crates/aft/src/commands/`) and adding a tool definition in each harness adapter (`packages/opencode-plugin/src/tools/`, `packages/pi-plugin/src/tools/`). Run `bun run format` and `cargo fmt` before submitting; CI rejects unformatted code.

---

## License

[MIT](LICENSE)

---

## Documentation

- [Tool reference](docs/tools.md): complete documentation for every tool
- [Configuration](docs/config.md): config schema, LSP, auto-install
- [CLI commands](docs/cli.md): setup, doctor, and cache management
- [Benchmarks](docs/benchmarks.md): search-index methodology *(numbers being finalized)*

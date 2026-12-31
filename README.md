<h1 align="center">AFT</h1>

<p align="center">
  <strong>Give your agent a proper IDE and OS.</strong><br>
  The sensorimotor cortex for coding agents. <br>
</p>

**AFT 1.0 comes with CortexKit.** Run `ck setup --with aft` to add it.
For OpenCode 1, Oh My Pi, Intel Macs, or use without the CortexKit service, use
[AFT 0.x from npm](https://www.npmjs.com/package/@cortexkit/aft).

To report a problem, run `ck doctor --issue`.

<p align="center">
  <img src="assets/aft_banner.jpg" alt="AFT, the sensorimotor cortex for coding agents" width="80%">
</p>

<p align="center">
  <a href="https://crates.io/crates/agent-file-tools"><img src="https://img.shields.io/crates/v/agent-file-tools?label=crate&color=blue&style=flat-square" alt="crates.io"></a>
  <a href="https://discord.gg/DSa65w8wuf"><img src="https://img.shields.io/discord/1488852091056295957?style=flat-square&logo=discord&logoColor=white&label=Discord&color=5865F2" alt="Discord"></a>
  <a href="https://github.com/cortexkit/aft/blob/main/LICENSE"><img src="https://img.shields.io/badge/license-MIT-green?style=flat-square" alt="MIT License"></a>
</p>

<p align="center">
  <a href="#what-is-aft">What is AFT?</a> ·
  <a href="#quick-start">Quick Start</a> ·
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

AFT is a tool provider for the CortexKit service. It serves Fonsos and their
workers, personal chats in OpenCode 2 and Pi through CortexKit's own plugin,
and apps connected through the MCP Gateway.

---

## Quick start

```bash
ck setup --with aft
ck health aft
```

Start a new session and ask your agent to explore or change a project.
For personal chats in OpenCode 2 or Pi, see
[Third-Party Harnesses](https://docs.cortexkit.io/modules/thalamus-harness).
Use the [CLI reference](docs/cli.md) to check or maintain AFT.

---

## Part of CortexKit

A brain isn't one organ. Neither is a capable coding agent.

**CortexKit** connects modules for different parts of an agent's work.

| Module | Region | What it does |
|---|---|---|
| **[Magic Context](https://github.com/cortexkit/magic-context)** | Hippocampus & medial temporal lobe | Self-managing context and long-term memory. Compresses history with no compaction pauses, and forms, consolidates, and recalls project knowledge across sessions. |
| **AFT** *(you are here)* | Sensorimotor cortex | Perceives code structure and acts on it precisely. |
| **Alfonso** | Prefrontal cortex | Plans and delegates work. Decides when to ask, verify, and commit. |

AFT perceives and acts; Magic Context remembers; Alfonso decides.

---

## 🧠 Sensory cortex: perceive

*The IDE's eyes.* How the agent *sees* your codebase: structure, meaning, and relationships instead of a wall of text.

- **`outline`**: list the symbols in a file or folder. When `github.read` is on, it also reads GitHub issue and PR discussions.
- **`zoom`**: open a function, class, or type. With `callgraph: true`, see what it calls and what calls it.
- **`search`**: find code by meaning as well as by text. Use Local AI Engine, an OpenAI-compatible provider, or Ollama for embeddings.
- **`callgraph`**: follow callers, callees, and data flow. Check what a change affects.
- **`inspect`**: check for errors, warnings, TODOs, dead code, unused exports, and duplicates.
- **`grep` / `glob`**: trigram-indexed regex search and file discovery, built in the background, persisted to disk, and kept fresh by a file watcher.

When a list is cut, the reply ends with `shown N of M <unit> (<reason>) · narrow: <knobs>`; absence of that line means the list is complete.

---

## ✋ Motor cortex: act

*The IDE's hands.* How the agent *changes* your codebase: at the level of symbols, not line numbers. Every mutation is parsed, formatted, and backed up before it touches disk.

- **`edit`**: find/replace with fuzzy matching, or replace a named symbol directly. Batch edits, multi-file transactions, and glob replace across matching files.
- **`write`**: write a file with auto-created directories, backup, formatting, and optional inline diagnostics.
- **`patch`**: multi-file `*** Begin Patch` format with atomic rollback.
- **`ast_search` / `ast_replace`**: structural search and replace using AST patterns with meta-variables.

---

## ⚙️ Brainstem: keep it alive

*The OS.* The autonomic layer. Long-running work, noisy output, and recovery, handled without the agent's attention.

- **`bash`**: run shell commands with output compression and sandbox checks. AFT can rewrite simple reads and searches to its own tools.
- **Background tasks**: spawn detached work with `background: true`, inspect with `bash_status`, kill with `bash_kill`, and block or watch for output with `bash_watch`. Tasks and their completions survive restarts.
- **Output compression**: multi-tier compression turns firehose CLI output (test runners, installers, `docker ps`, `kubectl`) into the few lines that actually matter, keeping errors and summaries while dropping the noise.
- **PTY**: real interactive terminal sessions for REPLs and terminal apps (python, node, vim, even a nested agent). Drive them with `bash_write`, inspect rendered screen state with `bash_status`.
- **`safety`**: undo file changes, save named checkpoints, and restore them. Undo history survives restarts when Local history is on.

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

Plain `read`/`edit`/`write` and trigram-indexed `grep`/`glob` work with text regardless of language. **AST** is structural `ast_search`/`ast_replace`. **Semantic** is `search` embedding coverage. **Refactor** is symbol move plus function extract and inline; *partial* means extract and inline only, without cross-file move.

Objective-C `.h` headers continue to use the C grammar in v1, so Objective-C interfaces declared only in headers may outline imperfectly compared with `.m`/`.mm` implementation files.

Metal uses the C++ grammar because there is no maintained tree-sitter-metal grammar; covered shader qualifiers still produce ordinary function symbols. CUDA uses the dedicated tree-sitter-cuda grammar so kernel launches remain call expressions, and `__global__` definitions render as `kernel` symbols. TOML is structural for outline, zoom, and semantic chunking, but is intentionally absent from AST pattern tools because its key grammar does not accept ast-grep's identifier metavariable sentinels. Nix supports outline, zoom, AST search/replace, and semantic chunking, but its Imports and Refactor columns are intentionally blank and it contributes no call-graph edges: bindings are not declarations; standalone bindings and `inherit` clauses use contextual patterns, while complete Nix expressions use the normal AST pattern path. `$NAME` metavariables are rewritten to `_NAME`, so an identifier of `_` followed by an all-uppercase name (`_FOO`) is read as a metavariable, while `_module.args`, `_Foo`, and `__functor` stay literal.

Indexes honor `.gitignore` and an optional `.aftignore` (same syntax) for paths git can't exclude, such as submodules. Naming a file explicitly in `grep` searches it even when ignored, matching ripgrep.

---

## Architecture

CortexKit starts the AFT Rust program as `ck-aft`. The service routes tool calls
to it and supplies the session's project and permissions. Sessions on the same
project can share warm indexes while keeping separate undo histories.

AFT data lives under a shared CortexKit storage root (`~/.local/share/cortexkit/aft/`). Backups, search indexes, and downloaded LSP servers persist there across sessions.

See [ARCHITECTURE.md](ARCHITECTURE.md) for the full layer map and the [tool reference](docs/tools.md) for every tool.

---

## Configuration

AFT uses defaults until you change them. Open Agent Foundational Toolkit in
the Alfonso app's settings, or edit `aft.jsonc` at the user or project level.
To keep AFT from indexing a project, set `indexes.trigram`, `indexes.semantic`
and `indexes.callgraph` to `false` in `<project>/.cortexkit/aft.jsonc`.

| Key | Purpose |
| --- | --- |
| `inspect.duplicates.expected_mirrors` | List of `{"source": globA, "mirror": globB}` objects for intentional copies. `inspect` counts matching groups but leaves them out of its findings. |

See the [configuration reference](docs/config.md) for settings and the
[CLI reference](docs/cli.md) for setup, diagnostics, and maintenance.

---

## Development

AFT is a Cargo workspace. Use the stable Rust toolchain (1.92 or newer).

From-source builds use the platform's native C/C++ build tools for the built-in
Tree-sitter grammars. The default build does **not** require CMake and does
not include downloaded-grammar support.
To include the Pulley-interpreted downloaded grammars used by released binaries,
build with `--features wasm-grammars`. That optional feature
also requires **CMake 3.18 or later** on `PATH` while building; installed binaries
do not need CMake at runtime. Check the prerequisite with
`bash scripts/check-cmake.sh` before building with the feature.

```sh
cargo build --release  # Rust binary
cargo fmt --all -- --check
```

See [Contributing](CONTRIBUTING.md) for test commands. Tests that use real
TypeScript language servers need `scripts/install-typescript-test-servers.sh`.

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

See [STRUCTURE.md](STRUCTURE.md) for the workspace layout.

---

## Contributing

For faults, run `ck doctor --issue`. For a proposed change, see
[Design first](CONTRIBUTING.md#design-first) before opening a pull request.

Tool definitions live in `crates/aft-subc/src/tool_definitions/`.
Run `cargo fmt` before submitting Rust changes.

---

## License

[MIT](LICENSE)

---

## Documentation

- [Tool reference](docs/tools.md): complete documentation for every tool
- [Configuration](docs/config.md): config schema, LSP, auto-install
- [CLI commands](docs/cli.md): setup, diagnostics, and cache management
- [Benchmarks](docs/benchmarks.md): search-index methodology *(numbers being finalized)*

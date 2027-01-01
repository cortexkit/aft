# Third-party notices for the installer ZIPs

The release workflow runs the shared notice generator for the six shipped Rust
targets. Windows resolves both `crates/aft` and `crates/aft-mxc-launch`, enabling
`agent-file-tools/wasm-grammars` only for `crates/aft`. The same target, release
features, and Rust version are used to check the finished ZIP. The Cargo
section varies by target; the shared supplemental component list identifies
components that only ship on some targets.

## Components and inclusion evidence

| Component | How it gets into the ZIP |
| --- | --- |
| SQLite | [`crates/aft/Cargo.toml`](../crates/aft/Cargo.toml) enables `rusqlite/bundled`. The locked `libsqlite3-sys` 0.40.0 build script compiles `sqlite3/sqlite3.c`. The shared action detects the bundled copy and lists its public-domain blessing separately from the Rust bindings' MIT license. |
| jemalloc | [`crates/aft-base/Cargo.toml`](../crates/aft-base/Cargo.toml) enables the allocator only on Linux. The locked `tikv-jemalloc-sys` links jemalloc `5.3.0-1-ge13ca993e8ccb9ba9847cc330696e02839f328f7`; the action lists its BSD notice separately from the Rust bindings' license. |
| liblzma | `lzma-sys` 0.1.20 builds XZ Utils 5.2.5's `liblzma` and two `tuklib` C files on MSVC. On other targets it does so if it cannot use system liblzma or static linking is requested. The action includes the public-domain notice, not the license of the non-shipped XZ command-line tools. |
| libwebp | [`aft-tools`](../crates/aft-tools/Cargo.toml) uses `libwebp-sys` with its bundled C build. The native component entry records the BSD terms and patent grant separately from the Rust bindings' MIT license. |
| Tree-sitter native runtime and grammars | [`crates/aft-parse/Cargo.toml`](../crates/aft-parse/Cargo.toml) lists the locked `tree-sitter` and grammar crates. Their build scripts compile the native runtime and parser/scanner C code. The published SCSS fork does not include the upstream license text, so we list it separately. Tree-sitter also includes the ICU and portable endian headers in `lib/src/unicode.h`; their terms are independent of Tree-sitter's MIT license. |
| Wasmtime and Pulley | AFT's `wasm-grammars` feature enables the Wasmtime-backed runtime in [`crates/aft-parse`](../crates/aft-parse/Cargo.toml). The locked Wasmtime crates cover their bundled helper C/assembly sources under their declared license, including its LLVM exception. The C runtime embeds Tree-sitter's own MIT-licensed WASM standard library (`wasm_store.c` includes `wasm-stdlib.h`). The separate WASM programs in the grammar cache do not ship with the binary. |
| MXC SDK | Windows release jobs separately build [`aft-mxc-launch`](../crates/aft-mxc-launch/Cargo.toml), which links the pinned Microsoft `mxc-sdk` with its default (empty) feature set. The launcher ships next to `ck-aft.exe`; the SDK's optional WSL and microVM bundles are not enabled. |
| ai-tokenizer | [`aft-tokenizer`](../crates/aft-tokenizer/README.md) compiles `claude_data.rs`, generated from the npm package's Claude encoding. The source version is recorded in [`benchmarks/compression-tokens/bun.lock`](../benchmarks/compression-tokens/bun.lock) and the crate's [component list](../crates/aft-tokenizer/licenses/components.json). No Node modules are needed to build or run the binary. |
| Public Suffix List | [`psl.rs`](../crates/secret-rules/src/scope/psl.rs) pins the original dataset and includes it with `include_str!`. The crate's [component list](../crates/secret-rules/licenses/components.json) links to the exact MPL source. |
| Adobe PDF mapping data and font metrics | [`aft-documents`](../crates/aft-documents/Cargo.toml) links `pdf_oxide`, which embeds Adobe CMap, character collection, glyph-name and Core 14 metric tables. The [component list](../crates/aft-documents/licenses/components.json) carries those notices separately from the Rust library's license. |
| OpenCode PowerShell scanner | [`aft-shell`](../crates/aft-shell/src/bash_permissions/powershell/lex.rs) compiles a Rust port of OpenCode's scanner. The action reads its upstream MIT notice from [`aft-shell`'s component list](../crates/aft-shell/licenses/components.json). |
| Other ported code | `aft-edit` (OpenCode, oh-my-pi), `aft-inspect` (fallow), `aft-parse` (ast-grep, codegraph, OpenCode) and `aft-subc` (Codex, oh-my-opencode) each have a component list whose entries name what the port covers. The lists are published with their crates, and the action reads them for the ZIPs. |

The release links ONNX Rust bindings with `load-dynamic`. The ONNX Runtime
shared library and embedding, reranking and scan-reading model snapshots are
installed separately; none are included in these ZIPs. The repository's
[`grammars/`](../grammars/README.md) pins, test fixtures and grammar release
pipeline do not supply packaged binaries here; AFT embeds its own download
manifest and fetches actual WASM grammars separately. The JavaScript packages
and their built web assets are not embedded. AFT-authored configuration, tool
schemas and templates are not third-party components.

PaddlePaddle publishes the scan-reading downloads under the
[Apache License 2.0](https://www.apache.org/licenses/LICENSE-2.0):

- [PP-OCRv6 small detection](https://huggingface.co/PaddlePaddle/PP-OCRv6_small_det_onnx/tree/28fe5895c24fd108c19eb3e8479f4ab385fbfc62), commit `28fe5895c24fd108c19eb3e8479f4ab385fbfc62`.
- [PP-OCRv6 small recognition and its character list](https://huggingface.co/PaddlePaddle/PP-OCRv6_small_rec_onnx/tree/b8f84f0b80c529de40b4fbb3544b84fa7233a513), commit `b8f84f0b80c529de40b4fbb3544b84fa7233a513`.
- [PP-LCNet document orientation](https://huggingface.co/PaddlePaddle/PP-LCNet_x1_0_doc_ori_onnx/tree/7330ab7039123e46af2dc03154b9969aa412c61d), commit `7330ab7039123e46af2dc03154b9969aa412c61d` (benchmark comparison).

In particular, `aft-subc/src/subc/rich_ui/notices/` contains AFT's notification
UI, not licensing notices. Its empty component list records that distinction.

## npm packages

The six platform packages hold the same binaries as the ZIPs. Before publishing,
[`stage-npm-notices.py`](../scripts/stage-npm-notices.py) copies the notices out of
the ZIPs and adds AFT's license, and `validate-packages.mjs --check-platform-packs`
refuses a package without either. The GitHub release has the same notices beside its
bare binaries, as `THIRD-PARTY-NOTICES-<platform>.md`.

The JavaScript packages have a `THIRD-PARTY-NOTICES.txt` that is written by hand
for code we took from other projects. Dependencies that `bun build` copies into
`dist` are listed by [`bundled-notices.mjs`](../scripts/bundled-notices.mjs) in
`dist/THIRD-PARTY-NOTICES.txt` during each build. Each package also has a copy of
AFT's [`LICENSE`](../LICENSE), which npm publishes with it.

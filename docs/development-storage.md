# Development builds and production storage

AFT's account-owned storage root is `~/.local/share/cortexkit/aft` on Unix
(including macOS), resolved from the effective account's passwd entry rather
than `HOME` or XDG overrides. On Windows the fence always protects
`<process-token-profile>\AppData\Local\cortexkit\aft`, resolving the profile
with `GetUserProfileDirectoryW` on the current process token. That lookup is
independent of substituted `HOME`, `USERPROFILE`, and `LOCALAPPDATA` values.

Windows also protects the LocalAppData root returned by `SHGetKnownFolderPath`
when it succeeds. The shell lookup can reflect redirected or environment-expanded
paths, so it is an additional protected root, not the account identity source.
`KF_FLAG_DONT_VERIFY` permits lookup without requiring the directory to exist.
If neither account lookup supplies a protected root, debug writes are refused
with `dev_build_refused_production_migration` and a reason naming the unresolved
lookup, rather than panicking or permitting the write. Symlink aliases and
not-yet-created descendants are checked against every protected root.

Debug assertions identify the builds that tests and developers normally run.
For example, `cargo test --features test-hooks -p agent-file-tools` runs debug
builds. Its subprocess tests use `aft` or, for stdin tests, `aft-pipe`.
Those builds cannot write the account's production store by default. The fence
uses `cfg!(debug_assertions)` directly; it does not require a release-card
feature, a compile-time environment marker, or a packaging-specific build path.

Optimized release builds, including ordinary `cargo build --release`,
`cargo install`, distro packages and the release-inheriting `stage` profile,
are allowed automatically. Requiring packagers to remember extra flags would
risk shipping an upgrade that refuses every user's store migration. A test or
benchmark that intentionally runs an optimized binary must therefore isolate
its HOME/XDG and storage explicitly; the debug-build fence is not a substitute
for harness isolation.

Debug builds fail closed with `dev_build_refused_production_migration` before
creating or migrating a production database. An existing `aft.db` at exactly
the current schema can be opened **read-only**, without writable-open PRAGMAs.
All production versioned-record writes are refused, not only forward schema
changes. This conservative policy avoids guessing a deployed card's write
format when the reader floor is absent or stale: in particular, a newer build
cannot upgrade bash-task metadata (for example format 6 to 7), publish search,
semantic, symbol or callgraph artifacts, or write backup/checkpoint, ownership,
view/blob/alias/import stores or the reader floor. Use a disposable root for
normal development; production writes are not needed to inspect a matching DB.
The independent Rust test-storage assertion still requires explicit isolated
storage for test contexts.

## Exceptional operator opt-in

For a deliberate production migration, first stop writers and back up the
**whole** storage root, including SQLite WAL files. Then opt in for that one
invocation with `AFT_ALLOW_PRODUCTION_MIGRATION=1`. Only the exact value `1`
authorizes the debug writer. This bypasses the development write fence, not
the newer-reader/downgrade refusal. Do not export it in a shell profile, test
runner, CI job or harness. Prefer placing a reviewed release card instead.

## Test isolation

Use the Rust test helpers to launch AFT with explicit, disposable storage.
When launching a development program manually, point `AFT_STORAGE_DIR` at a
disposable directory. Use a throwaway `HOME` and XDG directories, or a throwaway
profile and `LOCALAPPDATA` on Windows. Do not reuse the production service's
settings or storage. Leave `AFT_ALLOW_PRODUCTION_MIGRATION` unset.

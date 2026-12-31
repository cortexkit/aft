# Worker guide: AFT

The commands to build, check and test this repository, the commands not to use, and how to tell that a check really ran. Use the exact commands here. Never substitute a bare package-runner name (`npx biome`, `npx tsc`): from a package folder it can fetch an unrelated npm package and "pass" without checking anything.

A check that prints nothing and exits 0 is not a pass unless this guide says that check is silent on success. Report the version line and the number of checks run.

## Rust (`crates/aft`, package `agent-file-tools`)

Integration suites require `--features test-hooks` explicitly. Lib-only tests do
not need it; production and release builds must never enable it.

Unit tests live in the crate that owns the code: `aft-engine`, `aft-tools`,
`aft-subc`, or the top layer `agent-file-tools`. Run a filtered test with
`-p <that crate>`: `-p agent-file-tools --lib` runs only the top layer's own tests.

| Gate | Command | Proof it ran |
|---|---|---|
| Format | `cargo fmt --all -- --check` | Silent on success. Show `cargo fmt --version` and exit 0. |
| File size | `python3 scripts/check-file-sizes.py` | `File size check passed`. Run it before every delivery. Never raise a pin: split the file by area. When a pinned file shrinks, lower its pin to the exact new count. |
| Windows compile | `RUSTFLAGS="-D warnings -A deprecated" cargo check -p agent-file-tools --tests --target x86_64-pc-windows-gnu --features test-hooks` | `Finished` line. Run it with `runon: "linux"`: the Linux job image has the `x86_64-pc-windows-gnu` target and MinGW, and the Windows machine has neither. Compile-only: it cannot catch Windows runtime failures. |
| Unit (lib) | `cargo test -p agent-file-tools --lib -- <filter>` | `test result: ok. N passed` with N > 0. A filter that matches nothing reports `0 passed`, which is not a pass. |
| Binary tests | `cargo test -p agent-file-tools --bin aft -- <filter>` | Same as above. Shared infrastructure (locks, leases, capability gates, path identity) breaks fixtures here too. |
| Integration | `cargo test --features test-hooks -p agent-file-tools --test integration -- <filter>` | Same as above. |
| Windows native tests | `bash scripts/windows-gate.sh --filter <filter>` or `cargo test -p agent-file-tools --lib -- <filter>` | Run with `runon: "windows"`. The Windows job snapshots tracked and untracked files, but not ignored files. A gate filter that runs zero tests fails. |
| Other test targets | `--test engine`, `--test list_envelope`, `--test rest`, `--test semantic`, `--test alert`, `--test watcher_integration`, with `--features test-hooks` | Same as above. |
| Real rust-analyzer | prefix with `AFT_TEST_REQUIRE_RUST_ANALYZER=1` | Without it, real-server tests skip silently. |
| Full suite | `cargo test --features test-hooks -p agent-file-tools`, or `scripts/rust-test-gate.sh` | The gate prints `GATE PASSED` / `GATE FAILED` as its last line. |

### Build server jobs (`runon`)

- **Leave Cargo incremental at its profile default.** Dev and test builds use incremental compilation for faster warm rebuilds, including on build servers; release builds leave it off. GitHub CI sets `CARGO_INCREMENTAL=0` for one-shot builds so sccache can cache them.
- Before a Linux build-server job that needs the daemon, run `scripts/stage-subc-core-for-runon.sh` locally. It stages the daemon under `.aft-ci/`, untracked so the job copies it. Delete `.aft-ci/` before you deliver: its 6 MB archive is over the 5 MiB limit for saving a checkout's untracked files, so a cancelled or reclaimed checkout can't be saved and stays on disk.
- **Size the job to the work.** Each vCPU you request holds one of the server's shared slots for the whole job. Memory, not CPU, is what usually makes a job wait: a server must have the stated memory plus half again free, and a job asking 16 GB can't run on the overflow servers (largest about 12.5 GB). A filtered test run in one area crate builds and runs one test binary, which uses about one core and rarely more than 6 GB, so it uses `linux,2c,8gb` (or `linux,1c,8gb`). Use `12gb` for builds of the `agent-file-tools` facade's test targets or a whole-workspace build, or after an 8 GB job was killed for memory; AFT's big jobs used at most 5.7 GB on 22 and 23 December 2026. Use `16gb` only after a 12 GB job was killed for memory. A job can also start on an overflow server, usually within seconds, when it asks for at most `8c` and `12gb`, has a `timeout` of one hour or less, and no `net`. Workers do not run the full suite; your head runs it once when it integrates several deliveries. If a job is refused with `queue_wait_exceeded` while waiting on permits (`waiting_on=permits`, or an older job ahead needs more free permits), resubmit it with fewer vCPUs or less memory (down to `linux,1c,8gb`) rather than waiting or asking: a smaller job compiles slower but starts. If the refusal says an earlier job still holds your workspace, fewer vCPUs won't help: wait for that job to finish, or stop it with `bash_kill` if it is yours and no longer needed.
- **A long wait for a server is normal, so don't ask about it.** The line goes by age: a job that you cancel and send again starts at its end. Leave it queued for up to three hours, prepare the delivery meanwhile, and deliver when it has run. Only a job that was refused, or that waits longer, is a question.
- **Few servers, many jobs.** Overflow servers may be missing for weeks. Pass a `timeout` of at most 3400000: jobs without one, or with a longer one, wait much longer for a server. One job per change: check the compile first, then run its tests in the same script. Never repeat a red run without a change, and end a job whose result nobody needs any more.
- **Tests that hand a saved key to a command can't pass on the Linux build servers.** Their kernel has no Yama, so AFT refuses these commands there: 14 tests of `aft-subc`'s `secret_bash` fail whatever you do. GitHub's Linux runners can run them; name them in your report instead of looking for a fault.
- **Commit first, then submit, in separate steps.** The job snapshots the checkout when it is accepted. A commit sent in the same parallel step can land after the snapshot. Print `git log -1` as the job's first line so the output shows what ran. Windows jobs get a plain copy of the files with no `.git` folder, so `git` fails there: print the commit id you verified locally as a literal instead (`echo <sha>`).
- **Keep gate scripts out of ignored paths.** The job copies tracked and untracked files, but not ignored ones, so a script under `.cortexkit/` or `target/` is missing on the server.
- **Write long output to a file inside the job and print a summary.** A job that streams tens of megabytes back can lose its connection and come back with an unknown result.
- **Submit every job that may run over a few minutes with `background: true`.** A foreground call that is cancelled (a runner restart, a lost connection) stops its build-server job too, by design. A background task keeps running, and its completion notice reaches you. Wait for that notice; don't poll.
- **Keep a heartbeat on stdout.** When output goes to a file, also print a short progress line at least once a minute (for example `tail -f` of that file in the background, or a phase line per step). Nobody can see inside a running job, the build-server owner included, so a silent job can't be told apart from a hung one. Give each long step inside the job its own time limit that prints which step it was in when it fires.
- **Build a scratch copy of the source with its own target folder.** Linux jobs share the checkout's warm build folder (`CARGO_TARGET_DIR=/run/motor/target`). A copy built there, for example a red-first proof under `$TMPDIR`, leaves its outputs where later jobs in the real checkout reuse them as current, so a gate can pass on old code. Give the copy `CARGO_TARGET_DIR=$TMPDIR/copy-target` or `--target-dir`. If it already happened, `cargo clean -p <crates>` repairs it.

Mandatory when you touch them:
- A list-cutting site (`.take(`, `truncate(`, a cap): register it, then run `cargo test --features test-hooks -p agent-file-tools --test list_envelope`.
- A new file under the search engine: register its owner, then run `cargo test --features test-hooks -p agent-file-tools --test engine`.
- An agent tool argument: regenerate with `bun run --cwd packages/opencode-plugin build:tool-schemas`. The committed `crates/aft-subc/src/subc_tool_schemas.json` must match byte for byte.
- Config keys or the resolver: run `bun scripts/capture-config-parity.ts` (zero diff), then `cargo test --features test-hooks -p agent-file-tools --test integration config_parity`.
- Search ranking or routing files (the `RANKING_FENCE_PREFIXES` in `benchmarks/aft-search/search_quality_lib.py`): say so in your report. The train needs a search-quality descriptor, and ranking changes need benchmark evidence.

## TypeScript (`packages/*`)

Build the bridge first whenever you change it: `bun run --cwd packages/aft-bridge build`. The plugins import its `dist/`. A stale `dist/` gives "export not found" or "property does not exist" errors that look like your bug.

| Gate | Command | Proof it ran |
|---|---|---|
| Lint (Biome 2.x) | `bun run lint` at the repo root | `Checked N files`. Show `./node_modules/.bin/biome --version`. |
| Typecheck | `bun run --cwd packages/<pkg> typecheck` | Exit 0. Name the package. |
| Unit tests | `bun run --cwd packages/<pkg> test:unit` | `N pass` / `0 fail` with N > 0. |
| End-to-end tests | `bun run --cwd packages/opencode-plugin test:e2e` (and pi-plugin) | Same as above. They spawn `target/debug/aft`. |

New test files go under `src/__tests__/`. A guard fails the suite on any test file elsewhere.

## Do not
- **Pipe a gated command** (`cmd | tail`, `cmd | grep`). The pipe's exit code hides the failure. Run it bare, or save output to a file and read the file.
- **Run TypeScript end-to-end suites while cargo is building** the same checkout. Cargo rewrites `target/debug/aft` mid-run and every bridge test fails with "Bridge shutting down".
- **Run the plugin end-to-end or permission suites from a worktree under `/tmp`.** The temp-directory permission exemption makes their assertions wrong.
- **Generate synthetic CPU load** (busy loops, stress tools). To test timing under load, use the injected-delay test hooks (`test-timing-hooks`) or a narrower deadline.
- **Run `aft_inspect` on Rust files while your own build or tests are compiling.** Its rust-analyzer check can hold the target lock.
- **Send a `read` in the same step as the bash command whose effect it checks** (for example a `git checkout --` revert). Parallel calls race, and the read can finish first and show the old file. Read in the next step.
- **Write closing keywords** (`Fixes #N`, `Closes #N`, `Resolves #N`) in commit messages. Write `(#N)`.
- **Write scratch files to `/tmp` or `$TMPDIR`** (diffs, logs, extracted outputs). Reading them back raises a permission ask your head has to answer. Keep scratch under `target/` in your worktree, which is git-ignored and readable without asking.
- **Edit `ARCHITECTURE.md` or `STRUCTURE.md`** to log a change.

## Before you report
- Publication source changes do not need generated docs or alignment commits.
  Run `node scripts/release-gate-v049.mjs --check-inputs` after committing the
  source (requires the `v0.48.1` tag and the built bridge). Run it in your
  worktree, not with `runon`: build-server snapshots carry no git tags, so it
  always fails there. It prints six staged
  transitions and `release gates passed`; it never runs a native build.
  The reviewed legacy-vocabulary allowlist remains an input: update it explicitly
  only when intentionally changing a reviewed occurrence, never in preflight.
  Release snapshots are automatically prepared and validated by `release.sh`
  and the publish workflow, outside Git. To validate a saved snapshot without
  regenerating it: `node scripts/release-gate-v049.mjs --snapshot-dir <dir> --candidate`.
- Test what you changed, and only that. For a bug fix, add a test that fails without the fix. Run the filtered tests for the code you touched in one job, plus the Windows compile when you changed platform-specific code. Do not run the full suite, mutation or break checks (reverting a fix to show a test fails), or repeated runs to prove stability: each one recompiles the whole crate and holds a shared build-server slot. Your head integrates several deliveries and runs the full suite once.
- If a gate could not run, say which one and why. Do not report it as passed.

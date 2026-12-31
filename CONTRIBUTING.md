# Contributing

To try AFT in CortexKit, run `ck setup --with aft`. AFT 1.0 requires CortexKit
service 0.25.68 or later.

For a bug report, run `ck doctor --issue`. Review the output before posting it.
Report vulnerabilities [privately](SECURITY.md).

## Design first

Open an issue describing the change you want to make and why. A maintainer
reads it and, once the approach is agreed, adds the `design-approved` label to
the issue. Then open the pull request with `Approved issue: #N` in the
description (the pull request template has the line). Please don't use a
closing keyword such as `Closes #N`: GitHub would close the issue as soon as
the pull request merges, before the release carrying the change ships.
Maintainers close issues when the fix ships.

The `design-gate` check enforces this: a PR without a linked, `design-approved`
issue cannot be reviewed or merged, and a PR opened or marked ready for review
before the label lands is put back into draft. When the label is applied, the
pull request is marked ready for review automatically if the gate is what put
it into draft; a pull request you opened as a draft yourself stays a draft. A
maintainer can label a pull request `trivial` instead when there is no design
to agree. The gate is the fleet's
shared one, run from `cortexkit/subconscious`; the same rules apply on every
CortexKit repository.

Draft PRs are welcome at any time as proposals — open one whenever showing code
is the clearest way to make the point. It stays a draft until its issue is
approved.

Typo-class fixes do not need an issue. Open the PR; a maintainer applies the
`trivial` label to it and the gate stands down.

## Before you push

Run `cargo fmt --all` and `python3 scripts/check-file-sizes.py`.

## Rust test hooks

Run the package's tests with `cargo test --features test-hooks -p agent-file-tools`.
The `integration` and `rest` targets fail to compile without `test-hooks`.
Cargo also needs `test-hooks` to select `sandbox_acceptance`. Lib-only tests
(`cargo test -p agent-file-tools --lib`) do not need it.

Tests that talk to AFT over stdin launch `aft-pipe`, not `aft`. Targets that use
the shared stdin test helper, including `watcher_integration`, fail to compile
without `stdin-loop`. The `test-hooks` feature enables it, so there is no need
to pass both. Tests of the shipped entry point use `aft`. Do not enable either
feature in a production build.

To test two custom binaries, set `AFT_TEST_AFT_BINARY` for `aft` and
`AFT_TEST_AFT_PIPE_BINARY` for `aft-pipe`. Without an override, the helpers use
nextest's executable path if available, then Cargo's. The stdin tests never
fall back to `aft`.

There is no root JavaScript install. To run tests that use real TypeScript
servers, run `scripts/install-typescript-test-servers.sh target/typescript-test-servers`.
Export the paths it prints. Without those paths, the real-server tests report skips.

## Tests that read AFT's own source

A source guard parses source files of this repository and gives the same answer on
every platform, so nextest runs it on Linux only. Put `source_guard` into the name
of the test or its module, and the filter in `.config/nextest.toml` applies. Leave
the words out if the answer depends on the platform. Parse only files whose text
contains a word the guard looks for: parsing all of them takes a debug build over
a minute.

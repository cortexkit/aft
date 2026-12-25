# gh routing shim fixtures

Fixture corpus for the `gh` routing shim (`crates/aft/src/gh_shim.rs`).

`initial-manifest-v1.json` and the `v*-manifest.json` files are lists of commands as AFT once downloaded them,
one per version, with synthetic repositories and bots. AFT no longer reads
such lists. The classifier admits each command only from a certain version on, and its
tests use these lists to hold that. `v22-additions.json` and `v23-additions.json`
are the rows that those versions added to the v20 list.

## Wire fixtures

The wire-schema golden `gh-route-result-v1-golden.json`, `holder-responses-v1.json`,
`classification-v1.json`, `mechanical-r3-v1.json`,
`governed-regressions-v1.json`, and `self-report-v1.json` describe the
holder-facing wire and classification contract. The request bytes the shim actually sends are captured, with a
drift test, in `docs/investigations/gh-shim-wire-goldens/requests/`.

## Plexus github_read vectors

`plexus-github-read-bot/` holds byte-for-byte copies of Plexus's own
github_read contract vectors, so the shim's reply decoder is tested against
exactly what Plexus emits. Source: plexus commit `8d8aff87`,
`crates/plexus-module/tests/fixtures/github-read-bot/`. Do not edit or
re-format them; copy a new revision from Plexus instead.

| fixture | case |
| --- | --- |
| `job-log-range-display-text.{request,reply}.json` | job-log page whose `offset`/`length`/`total_bytes` count raw log bytes (18 bytes from offset 100, starting with a colour code and ending inside a three-byte character) while `body` is display text (`"✓ ok\n\uFFFD"`, 10 bytes) |

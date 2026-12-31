# Feature configuration fixtures

See [current settings](../../docs/settings.md) for what AFT accepts today.
The [original specification](SPEC.md) and [inventory](inventory.md) are frozen
records of the feature-config work at AFT 0.57.2. The JSON files preserve that
baseline and the contracts used by Rust tests.

| Artifact | Frozen evidence |
| --- | --- |
| `registration-inventory.json` | Historical tool names and registration gates |
| `loader-inventory.json` | Historical settings discovery and input paths |
| `parity-baseline.json` | All pre-change config parity fixture IDs and the measured count |
| `consumer-responses.json` | Expected responses for off, building, unavailable, and partially ready indexes |
| `catalog.json` | Ordered plan-v1 tuples, runtime prerequisites and explicit exclusions |
| `harnesses.json` | Pinned setup plan harness selectors |
| `check-parity-baseline.mjs` | Guard against a missing pinned fixture ID |
| `migration-policy.json` | Retired settings, aliases, and release floors |

## Parity guard

From the repository root, run this **before** snapshot regeneration and after it; it pins the old IDs rather than only checking a self-derived fixture count:

```sh
node spec/feature-config/check-parity-baseline.mjs
cargo test --features test-hooks -p agent-file-tools --test integration config_parity
```

The first command checks each pinned ID's `expected.json` and fails even if other new fixture directories replace a deleted baseline directory. For an isolated negative control, set `AFT_PARITY_FIXTURES_ROOT` to a temporary copy of the fixture tree with one pinned directory removed; the error names that missing baseline case. Require both Rust tests to pass: `config_parity_resolves_captured_tiers_to_pinned_outcomes` (which requires at least 98 fixtures) and `config_parity_lsp_policy_is_resolved_in_rust`. The fixture count does not replace the pinned-ID check.

## Consumer fixture interpretation

An unavailable index does not erase normal matches. Findings and call-graph
edges that could not be collected are null, not empty. A response's `code`
is distinct from the index's `reason`.

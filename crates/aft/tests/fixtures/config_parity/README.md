# Configure tier fixtures

In each case, `user.jsonc` and `project.jsonc` hold the input tiers,
`harness.json` selects the harness where needed, and `expected.json` pins
the Rust resolver's outcome. The inputs come from the AFT 0.82.0 OpenCode
and Pi loaders. No plugin or JavaScript runtime is needed to run the test.

- Successful outcomes list settings that differ from their defaults. They
  always pin the native disable list, index switches, search registration
  decision and edit mode. Effective hashline mode also requires both edit and
  the read tool that supplies hashline tags. The cache opt-out bit is recorded
  separately from the path.
- Rejected outcomes list the native error messages, including which `bash.env`
  names a tier cannot set.

Run the check:

```bash
cargo test --features test-hooks -p agent-file-tools --test integration config_parity
```

When a resolver change intentionally changes the outcomes, regenerate them
with the ignored test and review the diff before committing:

```bash
cargo test --features test-hooks -p agent-file-tools --test integration config_parity_record_resolved_outcomes -- --ignored
```

If the checkout is read-only, set `AFT_CONFIG_PARITY_OUT` to a writable
directory. The recorder writes one `<case>/expected.json` there for each input.

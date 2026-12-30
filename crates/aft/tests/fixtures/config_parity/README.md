# Configure tier fixtures

The configure tiers captured from the AFT 0.82.0 OpenCode and Pi loaders are
frozen. In each case, `user.jsonc` and `project.jsonc` hold the input tiers,
`harness.json` selects the harness where needed, and `expected.json` states
the reviewed outcome. The `config_parity_resolves_captured_tiers_to_pinned_outcomes`
Rust test resolves those inputs and checks that outcome.

- **Shared decisions:** the fixtures pin `disabled_tools`, `indexes`, search
  registration, and the requested edit mode (standard unless explicitly
  set). Effective hashline mode also requires both edit and the read tool
  that supplies the tags used to address hashline edits.
  The search registration expectation is independent of index availability.
- **Rust-owned outcomes:** the remaining resolved fields, such as Bash
  priority, project filters, LSP, storage and formatter settings, are checked
  against the pinned outcomes by the Rust resolver test. Unlisted Rust-only
  fields must retain their defaults. The Rust test checks the rejection codes
  and current `ck doctor` guidance. It allows Rust to reject specific `bash.env`
  keys where the AFT 0.82.0 loader rejected only the section or accepted the file.
- **Process state:** storage location at plugin startup and the actual
  registered surface are not core settings derived from JSONC. Process-only
  keys are not in the captured tiers. The cache opt-out bit is checked
  separately in Rust because it is not serialized as part of the resolved path.

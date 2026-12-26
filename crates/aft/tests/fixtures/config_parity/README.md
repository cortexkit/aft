# Configure tier fixtures

Run `bun scripts/capture-config-parity.ts` with the bridge built. It calls
OpenCode's per-project pool loader and Pi's configure tier builder and checks
each layer's source, order, and unmodified text. The captured tier files are
inputs to the Rust parity test. `expected.json` is reviewed policy data, not a
generated TypeScript configure payload; the capture never rewrites it.

- **Shared decisions:** both sides check `disabled_tools`, `indexes`, search
  registration, and the requested edit mode (standard unless explicitly
  set). Effective hashline mode also requires both edit and the read tool
  that supplies the tags used to address hashline edits.
  The search registration expectation is independent of index availability.
- **Rust-owned outcomes:** the remaining resolved fields, such as Bash
  priority, project filters, LSP, storage and formatter settings, are checked
  against the pinned outcomes by the Rust resolver test. Unlisted Rust-only
  fields must retain their defaults. Rejection codes are checked at both
  boundaries, with the documented Bash environment exceptions in the test.
- **Process state:** storage location at plugin startup and the actual
  registered surface are not core settings derived from JSONC. The capture
  and handoff tests keep process-only keys separate from the tier array.
  The cache opt-out bit is checked separately in Rust because it is not
  serialized as part of the resolved path.

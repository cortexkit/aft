# Native tool definitions

Edit `<tool>.json` to change the argument `schema` or description `parts` that
the daemon serves. For a new tool, register the file in
`../subc/tool_definitions/sources.rs`. PowerShell is an overlay on `bash.json`.

`parts` is a list of strings and structured description fragments, such as
`{"tool":"read"}` or `{"needs":["read"],"parts":[" See ",{"tool":"read"}]}`.
The catalog renders these fragments with the tool names the recipient actually
sees, and omits guidance for unavailable tools.

Overlays apply in this order, independent of their order in the file:
`head` **or** `worker`, then `saved_keys`, `remote`, and `revisions` if enabled.
A reader uses the base with `revisions` if enabled. `powershell` applies on its
own: PowerShell uses the bash base without role, remote, or saved-key overlays.
`bash_watch` uses its base in worker catalogs and the `head` overlay in runner
head catalogs.

- `arguments.add` maps new argument names to their schemas. `remove` lists
  arguments to omit; removing an argument also removes it from `required`.
  `text` replaces the help for one argument at a time. `optional` and `require`
  list arguments whose requiredness changes.
- `parts` edits run in order. A `splice` uses a zero-based `at` index in the
  current list; a negative `at` counts back from the end. `remove` is a count;
  `insert` is a list of parts. Both may be omitted. `replace_all` with a `parts`
  list replaces the whole description when none of the base wording applies.

Raise the tool's version in `../subc/tool_provider/versions.rs` when its
schema or text changes. Run `cargo test -p aft-subc --lib --features test-hooks`.
The version guard prints the row to record under `definitions` in
`../subc/tool_provider/shipped_pins.json` after the bump. `schema_pins` maps old
callers' schema pins to their tool major versions; leave those entries intact.

While the plugins still ship, the five `subc_tool_*.json` files are parity
fixtures, not daemon inputs. A plugin-side change must agree with the native
definition. The parity test names the tool, combination and field to update.
Plugin-only arguments are not part of the native definitions.

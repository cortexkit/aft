# AFT notice templates v1.3

These opt-in `tool.catalog` replies and example `session.send` requests follow
`aft-notice-templates-v1.2`. The head and worker catalogs advertise `patch`
instead of `apply_patch` and no longer advertise `status`. Catalogs explain
how `path` narrows `search` and `conflicts`, now at version 1.1.0, and mark
the tools available through federation with `remote: true`.
The `*.sends.json` files and earlier vector versions remain unchanged.

Regenerate with `cargo test -p aft-subc --lib regenerate_notice_template_vectors -- --ignored`;
`notice_template_vectors_match_samples` compares every byte.

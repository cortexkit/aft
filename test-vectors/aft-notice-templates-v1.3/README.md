# AFT notice templates v1.3

These opt-in `tool.catalog` replies and example `session.send` requests follow
`aft-notice-templates-v1.2`. The head and worker catalogs advertise `patch`
instead of `apply_patch` and no longer advertise `status`, which changes their
`generation` and `catalog_digest`. The reader catalog and `*.sends.json` files
are unchanged. Earlier versions remain as published.

Regenerate with `cargo test -p aft-subc --lib regenerate_notice_template_vectors -- --ignored`;
`notice_template_vectors_match_samples` compares every byte.

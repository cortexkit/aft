# AFT notice templates v1.4

These opt-in `tool.catalog` replies and example `session.send` requests follow
`aft-notice-templates-v1.3`. The `aft.repeat_call.identical` template takes
only an `instruction` slot, so the rendered notice does not change as the
count and span increase. The drifting template and earlier vector versions
remain unchanged.

Regenerate with `cargo test -p aft-subc --lib regenerate_notice_template_vectors -- --ignored`;
`notice_template_vectors_match_samples` compares every byte.

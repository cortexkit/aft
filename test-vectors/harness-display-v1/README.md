# Personal tool display samples

These frozen AFT 0.82.0 recordings pin what OpenCode and Pi receive from tool
replies. Each `opencode/<tool>/*.json` or `pi/<tool>/*.json` file pairs a reply
with the display data for one case. Pi cases also pin structured output and,
where recorded, terminal updates.
[`harness_display_matches_plugin_vectors`](../../crates/aft-tools/src/harness_display/tests.rs)
checks those projections.

`pi/output-schemas.json` pins the structured output schema for each recorded
Pi tool. [`harness_display_is_negotiated_per_trusted_service_bind`](../../crates/aft-subc/src/subc/harness_display_tests.rs)
checks these schemas against the catalog served to a trusted Pi route.

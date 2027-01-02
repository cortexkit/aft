use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug)]
enum FenceRule {
    Exact(&'static str),
    Prefix(&'static str),
}

impl FenceRule {
    fn matches(self, path: &str) -> bool {
        match self {
            Self::Exact(expected) => path == expected,
            Self::Prefix(prefix) => path.starts_with(prefix),
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Exact(path) | Self::Prefix(path) => path,
        }
    }
}

#[derive(Clone, Debug)]
struct Slice {
    id: &'static str,
    fence: Vec<FenceRule>,
    landed_paths: Vec<&'static str>,
}

const SEMANTIC_MODULE_PREFIX: &str = "crates/aft-tools/src/commands/semantic_search/";
const SEARCH_STATE_PREFIX: &str = "crates/aft-index/src/search_state/";
const ORT_INSTALL_PREFIX: &str = "crates/aft-index/src/ort_install/";
const ENGINE_FIXTURE_PREFIX: &str = "benchmarks/aft-search/engine-fixtures/";
const ENGINE_TEST_PREFIX: &str = "crates/aft/tests/engine_";
const RANKING_DIRECTORY: &str = "crates/aft/src/ranking";
const AUDIT_PATH: &str = "crates/aft/tests/engine_audit_ownership_test.rs";
const FIRST_SLICE: &str = "A1-seam-comparator-descriptor";

const B_OWNED_EXACT: &[&str] = &[
    "crates/aft-index/src/query_shape.rs",
    "crates/aft-index/src/semantic_index.rs",
    "crates/aft-index/src/semantic_index/model.rs",
    "crates/aft-index/src/semantic_index/query_worker.rs",
    "crates/aft-index/src/semantic_index/root_state.rs",
    "crates/aft-index/src/semantic_index/symbol_encoding.rs",
    "benchmarks/aft-search/fixtures.json",
    "benchmarks/aft-search/real-query-manifest.json",
    "benchmarks/aft-search/real-query-baseline.json",
    "scripts/telemetry/cost-gate.sh",
];

const SEAM_PATHS: &[&str] = &[
    "crates/aft-tools/src/commands/semantic_search.rs",
    "crates/aft-tools/src/commands/semantic_search/mod.rs",
    "crates/aft-index/src/search_b2/plan_table.rs",
    "crates/aft-index/src/search_state/generation_token.rs",
];

fn slices() -> Vec<Slice> {
    vec![
        Slice {
            id: FIRST_SLICE,
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/comparator/"),
                FenceRule::Exact("benchmarks/aft-search/engine-fixtures/plan-table.json"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/checkout_gaps.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/comparator.rs"),
                FenceRule::Exact("crates/aft-index/src/search_state/candidate.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/data_file.rs"),
                FenceRule::Exact(
                    "crates/aft-index/src/search_state/evidence_descriptor.rs",
                ),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/embed_refusal.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/code_references.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/external_disk_check.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/external_exact.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/external_pattern.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/first_text_wait.rs"),
                FenceRule::Exact("crates/aft-index/src/search_state/generation_token.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/kind_priors.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/large_files.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/lane_gap.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/matching_source_cache.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/meaning_off.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/meaning_off_tests.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/mod.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/entry.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/entry/capture.rs"),
                FenceRule::Exact(
                    "crates/aft-tools/src/commands/semantic_search/entry/external_hook_tests.rs",
                ),
                FenceRule::Exact(
                    "crates/aft-tools/src/commands/semantic_search/entry/outside_folder_tests.rs",
                ),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/nearest_names.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/parse_preview.rs"),
                FenceRule::Exact("crates/aft-index/src/search_b2/plan_table.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/query_embedding.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/query_embedding_tests.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/recall_audit.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/regex_route.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/reply_hints.rs"),
                FenceRule::Exact("crates/aft-index/src/search_state/request_files.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/snippet_bounds.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/split_query.rs"),
                FenceRule::Exact("crates/aft-index/src/search_state/waits.rs"),
                FenceRule::Exact("crates/aft/tests/engine_comparator_test.rs"),
                FenceRule::Exact("crates/aft/tests/engine_lint_test.rs"),
                FenceRule::Exact("crates/aft/tests/engine_plan_table_test.rs"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/comparator/exact_tier_fixture.json",
                "benchmarks/aft-search/engine-fixtures/comparator/unit_3a_fixture.json",
                "benchmarks/aft-search/engine-fixtures/plan-table.json",
                "crates/aft-tools/src/commands/semantic_search.rs",
                "crates/aft-tools/src/commands/semantic_search/checkout_gaps.rs",
                "crates/aft-tools/src/commands/semantic_search/code_references.rs",
                "crates/aft-tools/src/commands/semantic_search/comparator.rs",
                "crates/aft-index/src/search_state/candidate.rs",
                "crates/aft-tools/src/commands/semantic_search/data_file.rs",
                "crates/aft-index/src/search_state/evidence_descriptor.rs",
                "crates/aft-tools/src/commands/semantic_search/external_disk_check.rs",
                "crates/aft-tools/src/commands/semantic_search/external_exact.rs",
                "crates/aft-tools/src/commands/semantic_search/external_pattern.rs",
                "crates/aft-tools/src/commands/semantic_search/first_text_wait.rs",
                "crates/aft-index/src/search_state/generation_token.rs",
                "crates/aft-tools/src/commands/semantic_search/kind_priors.rs",
                "crates/aft-tools/src/commands/semantic_search/large_files.rs",
                "crates/aft-tools/src/commands/semantic_search/embed_refusal.rs",
                "crates/aft-tools/src/commands/semantic_search/lane_gap.rs",
                "crates/aft-tools/src/commands/semantic_search/matching_source_cache.rs",
                "crates/aft-tools/src/commands/semantic_search/meaning_off.rs",
                "crates/aft-tools/src/commands/semantic_search/meaning_off_tests.rs",
                "crates/aft-tools/src/commands/semantic_search/mod.rs",
                "crates/aft-tools/src/commands/semantic_search/entry.rs",
                "crates/aft-tools/src/commands/semantic_search/entry/capture.rs",
                "crates/aft-tools/src/commands/semantic_search/entry/external_hook_tests.rs",
                "crates/aft-tools/src/commands/semantic_search/entry/outside_folder_tests.rs",
                "crates/aft-tools/src/commands/semantic_search/nearest_names.rs",
                "crates/aft-tools/src/commands/semantic_search/parse_preview.rs",
                "crates/aft-index/src/search_b2/plan_table.rs",
                "crates/aft-tools/src/commands/semantic_search/query_embedding.rs",
                "crates/aft-tools/src/commands/semantic_search/query_embedding_tests.rs",
                "crates/aft-tools/src/commands/semantic_search/recall_audit.rs",
                "crates/aft-tools/src/commands/semantic_search/regex_route.rs",
                "crates/aft-tools/src/commands/semantic_search/reply_hints.rs",
                "crates/aft-index/src/search_state/request_files.rs",
                "crates/aft-tools/src/commands/semantic_search/snippet_bounds.rs",
                "crates/aft-tools/src/commands/semantic_search/split_query.rs",
                "crates/aft-index/src/search_state/waits.rs",
                "crates/aft/tests/engine_comparator_test.rs",
                "crates/aft/tests/engine_lint_test.rs",
                "crates/aft/tests/engine_plan_table_test.rs",
            ],
        },
        Slice {
            id: "A2-exact-lane-memo-lifecycle",
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/exact/"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/exact_lane.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/exact_lane/batch.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/exact_lane/fallback_files.rs"),
                FenceRule::Exact("crates/aft-index/src/search_index/exact_lane.rs"),
                FenceRule::Exact("crates/aft-index/src/search_state/memo.rs"),
                FenceRule::Exact(
                    "crates/aft-index/src/search_index/path_order_held_rows_for_test.rs",
                ),
                FenceRule::Exact("crates/aft-index/src/search_index.rs"),
                FenceRule::Exact("crates/aft-index/src/search_state/mod.rs"),
                FenceRule::Exact("crates/aft/tests/engine_content_binding_test.rs"),
                FenceRule::Exact("crates/aft/tests/engine_exact_test.rs"),
                FenceRule::Exact("crates/aft/tests/engine_fallback_test.rs"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/exact/alf_specimen.json",
                "benchmarks/aft-search/engine-fixtures/exact/bounded_exhaustion_c4.json",
                "benchmarks/aft-search/engine-fixtures/exact/census_episodes.json",
                "benchmarks/aft-search/engine-fixtures/exact/fallback_bounds.json",
                "benchmarks/aft-search/engine-fixtures/exact/uncapped_ready.json",
                "crates/aft-tools/src/commands/semantic_search/exact_lane.rs",
                "crates/aft-tools/src/commands/semantic_search/exact_lane/batch.rs",
                "crates/aft-tools/src/commands/semantic_search/exact_lane/fallback_files.rs",
                "crates/aft-index/src/search_index/exact_lane.rs",
                "crates/aft-index/src/search_index/path_order_held_rows_for_test.rs",
                "crates/aft-index/src/search_state/memo.rs",
                "crates/aft-index/src/search_index.rs",
                "crates/aft-index/src/search_state/mod.rs",
                "crates/aft/tests/engine_content_binding_test.rs",
                "crates/aft/tests/engine_exact_test.rs",
                "crates/aft/tests/engine_fallback_test.rs",
            ],
        },
        Slice {
            id: "A3-anchored-lane",
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/anchored/"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/anchored_lane.rs"),
                FenceRule::Exact("crates/aft/tests/engine_anchored_test.rs"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_i_phrase_lane_unreachable.json",
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_ii_decoy_rejected_on_evidence.json",
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_iii_single_run_qualification.json",
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_iv_conjunction_negative.json",
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_ix_intermediate_occurrence_totality.json",
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_v_zero_runs_negative.json",
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_vi_too_short_run_negative.json",
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_vii_gap_tie_break.json",
                "benchmarks/aft-search/engine-fixtures/anchored/fixture_viii_repeated_runs_canonical_alignment.json",
                "crates/aft-tools/src/commands/semantic_search/anchored_lane.rs",
                "crates/aft/tests/engine_anchored_test.rs",
            ],
        },
        Slice {
            id: "A4-lexical-depth-prefix-fidelity",
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/lexical/"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/lexical_lane.rs"),
                FenceRule::Exact("crates/aft/tests/engine_lexical_depth_test.rs"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/lexical/depth-prefix.json",
                "crates/aft-tools/src/commands/semantic_search/lexical_lane.rs",
                "crates/aft/tests/engine_lexical_depth_test.rs",
            ],
        },
        Slice {
            id: "A5-blocks-tier-attribution-scoring",
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/blocks/"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/blocks.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/scoring.rs"),
                FenceRule::Exact("crates/aft/tests/engine_block_contract_test.rs"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/blocks/tier-attribution.json",
                "crates/aft-tools/src/commands/semantic_search/blocks.rs",
                "crates/aft-tools/src/commands/semantic_search/scoring.rs",
                "crates/aft/tests/engine_block_contract_test.rs",
            ],
        },
        Slice {
            id: "A6-paging-offset-trailer",
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/paging/"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/paging.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/trailer.rs"),
                FenceRule::Exact("crates/aft/tests/engine_paging_contract_test.rs"),
                FenceRule::Exact("crates/aft/tests/engine_trailer_contract_test.rs"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/paging/cases.json",
                "crates/aft-tools/src/commands/semantic_search/paging.rs",
                "crates/aft-tools/src/commands/semantic_search/trailer.rs",
                "crates/aft/tests/engine_paging_contract_test.rs",
                "crates/aft/tests/engine_trailer_contract_test.rs",
            ],
        },
        Slice {
            id: "A7-confidence-and-threshold-artifact",
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/confidence/"),
                FenceRule::Exact("benchmarks/aft-search/engine-fixtures/confidence-threshold.json"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/confidence.rs"),
                FenceRule::Exact("crates/aft/tests/engine_confidence_test.rs"),
                FenceRule::Exact("crates/aft/tests/engine_confidence_threshold_test.rs"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/confidence-threshold.json",
                "benchmarks/aft-search/engine-fixtures/confidence/cases.json",
                "crates/aft-tools/src/commands/semantic_search/confidence.rs",
                "crates/aft/tests/engine_confidence_test.rs",
                "crates/aft/tests/engine_confidence_threshold_test.rs",
            ],
        },
        Slice {
            id: "A8-provenance-and-telemetry",
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/provenance/"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/provenance.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/telemetry.rs"),
                FenceRule::Exact("crates/aft/tests/engine_provenance_test.rs"),
                FenceRule::Exact("crates/aft/tests/engine_telemetry_test.rs"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/provenance/telemetry.json",
                "crates/aft-tools/src/commands/semantic_search/provenance.rs",
                "crates/aft-tools/src/commands/semantic_search/telemetry.rs",
                "crates/aft/tests/engine_provenance_test.rs",
                "crates/aft/tests/engine_telemetry_test.rs",
            ],
        },
        Slice {
            id: "A9-agent-surfaces-and-continuity",
            fence: vec![
                FenceRule::Prefix("benchmarks/aft-search/engine-fixtures/surface/"),
                FenceRule::Exact("crates/aft-subc/src/subc_tool_schemas.json"),
                FenceRule::Exact("crates/aft/tests/engine_surface_contract_test.rs"),
                FenceRule::Exact("packages/opencode-plugin/src/__tests__/semantic.test.ts"),
                FenceRule::Exact("packages/opencode-plugin/src/tools/semantic.ts"),
                FenceRule::Exact("packages/pi-plugin/src/__tests__/semantic-renderers.test.ts"),
                FenceRule::Exact("packages/pi-plugin/src/__tests__/semantic.test.ts"),
                FenceRule::Exact("packages/pi-plugin/src/tools/semantic.ts"),
            ],
            landed_paths: vec![
                "benchmarks/aft-search/engine-fixtures/surface/cases.json",
                "crates/aft-subc/src/subc_tool_schemas.json",
                "crates/aft/tests/engine_surface_contract_test.rs",
                "packages/opencode-plugin/src/__tests__/semantic.test.ts",
                "packages/opencode-plugin/src/tools/semantic.ts",
                "packages/pi-plugin/src/__tests__/semantic-renderers.test.ts",
                "packages/pi-plugin/src/__tests__/semantic.test.ts",
                "packages/pi-plugin/src/tools/semantic.ts",
            ],
        },
        Slice {
            id: "A10-fence-and-ownership-audit",
            fence: vec![FenceRule::Prefix("crates/aft/tests/engine_audit_")],
            landed_paths: vec![AUDIT_PATH],
        },
        Slice {
            id: "C1-rerank-core",
            fence: vec![
                FenceRule::Prefix("crates/aft-tools/src/commands/semantic_search/rerank/"),
                FenceRule::Prefix("crates/aft-index/src/search_state/rerank/"),
            ],
            landed_paths: vec![
                "crates/aft-index/src/search_state/rerank/fixture.rs",
                "crates/aft-tools/src/commands/semantic_search/rerank/mod.rs",
                "crates/aft-index/src/search_state/rerank/mod.rs",
                "crates/aft-index/src/search_state/rerank/onnx.rs",
                "crates/aft-index/src/search_state/rerank/onnx/test_tuning.rs",
                "crates/aft-tools/src/commands/semantic_search/rerank/pool_export.rs",
                "crates/aft-index/src/search_state/rerank/remote.rs",
                "crates/aft-index/src/search_state/rerank/remote_fixture.rs",
                "crates/aft-index/src/search_state/rerank/slot.rs",
                "crates/aft-index/src/search_state/rerank/slot/retry.rs",
                "crates/aft-index/src/search_state/rerank/synapse.rs",
                "crates/aft-index/src/search_state/rerank/synapse_fixture.rs",
                "crates/aft-index/src/search_state/rerank/test_build_inputs.rs",
                "crates/aft-tools/src/commands/semantic_search/rerank/tests.rs",
            ],
        },
        Slice {
            id: "A11-live-engine-integration",
            fence: vec![
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/extensions.rs"),
                FenceRule::Exact("crates/aft/tests/engine_search_extensions_test.rs"),
            ],
            landed_paths: vec![
                "crates/aft-tools/src/commands/semantic_search/extensions.rs",
                "crates/aft/tests/engine_search_extensions_test.rs",
            ],
        },
        Slice {
            id: "search-layer-boundaries",
            fence: vec![
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/document_lane.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/document_question.rs"),
                FenceRule::Prefix("crates/aft-tools/src/commands/semantic_search/document_question/"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/folder_scope.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/path_lookup.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/pattern_request.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/semantic_search/response.rs"),
                FenceRule::Prefix("crates/aft-tools/src/commands/semantic_search/planner/"),
                FenceRule::Exact("crates/aft-tools/src/commands/data_search.rs"),
                FenceRule::Exact("crates/aft-index/src/data_layer/meaning_query.rs"),
                FenceRule::Exact("crates/aft-index/src/agent_pattern.rs"),
                FenceRule::Exact("crates/aft-engine/src/parent_search/external.rs"),
                FenceRule::Exact("crates/aft-index/src/search_b2/contracts.rs"),
                FenceRule::Exact("crates/aft-index/src/grep_executor/multi_path.rs"),
                FenceRule::Exact("crates/aft-index/src/grep_executor/merge.rs"),
                FenceRule::Exact("crates/aft-index/src/grep_executor/documents.rs"),
                FenceRule::Prefix("crates/aft-index/src/grep_executor/documents/"),
                FenceRule::Exact("crates/aft-index/src/document_list.rs"),
                FenceRule::Prefix("crates/aft-index/src/document_list/"),
                FenceRule::Exact("crates/aft-index/src/data_layer/runtime/documents.rs"),
                FenceRule::Prefix("crates/aft-index/src/data_layer/runtime/documents/"),
                FenceRule::Exact("crates/aft-index/src/data_layer/runtime/document_vectors.rs"),
                FenceRule::Exact("crates/aft-index/src/data_layer/runtime/document_vectors/tests.rs"),
                FenceRule::Exact("crates/aft-index/src/data_layer/document_notes.rs"),
                FenceRule::Exact("crates/aft-index/src/document_plane.rs"),
                FenceRule::Prefix("crates/aft-index/src/document_plane/"),
                FenceRule::Exact("crates/aft-index/src/document_inference.rs"),
                FenceRule::Exact("crates/aft-index/src/document_inference_tests.rs"),
                FenceRule::Exact("crates/aft-index/src/document_models.rs"),
                FenceRule::Exact("crates/aft-index/src/grep_executor/git_exclude.rs"),
                FenceRule::Exact("crates/aft-index/src/grep_executor/walk_coverage.rs"),
                FenceRule::Exact("crates/aft-index/src/search_index/file_scan.rs"),
                FenceRule::Exact("crates/aft-index/src/search_index/file_scan/container_tests.rs"),
                FenceRule::Exact("crates/aft-index/src/search_index/indexed_glob.rs"),
                FenceRule::Exact("crates/aft-index/src/zero_gaps.rs"),
                FenceRule::Exact("crates/aft-db/src/path_filters.rs"),
                FenceRule::Exact("crates/aft-parse/src/parser/file_language.rs"),
                FenceRule::Exact("crates/aft-parse/src/callgraph_store/dispatch_type_hints.rs"),
                FenceRule::Exact("crates/aft-index/src/data_layer/checkout/lifetimes.rs"),
                FenceRule::Exact("crates/aft-index/src/data_layer/checkout/recording/build_reports.rs"),
                FenceRule::Exact("crates/aft-tools/src/commands/inspect/entry.rs"),
                FenceRule::Exact("crates/aft-inspect/src/inspect/manager/flight_lifetime.rs"),
            ],
            landed_paths: vec![
                "crates/aft-tools/src/commands/semantic_search/document_lane.rs",
                "crates/aft-tools/src/commands/semantic_search/document_question.rs",
                "crates/aft-tools/src/commands/semantic_search/document_question/ranking.rs",
                "crates/aft-tools/src/commands/semantic_search/document_question/reply.rs",
                "crates/aft-tools/src/commands/semantic_search/folder_scope.rs",
                "crates/aft-tools/src/commands/semantic_search/path_lookup.rs",
                "crates/aft-tools/src/commands/semantic_search/pattern_request.rs",
                "crates/aft-tools/src/commands/semantic_search/response.rs",
                "crates/aft-tools/src/commands/semantic_search/planner/mod.rs",
                "crates/aft-tools/src/commands/semantic_search/planner/lane_plan.rs",
                "crates/aft-tools/src/commands/semantic_search/planner/readiness.rs",
                "crates/aft-tools/src/commands/data_search.rs",
                "crates/aft-index/src/data_layer/meaning_query.rs",
                "crates/aft-index/src/agent_pattern.rs",
                "crates/aft-engine/src/parent_search/external.rs",
                "crates/aft-index/src/search_b2/contracts.rs",
                "crates/aft-index/src/grep_executor/multi_path.rs",
                "crates/aft-index/src/grep_executor/merge.rs",
                "crates/aft-index/src/grep_executor/documents.rs",
                "crates/aft-index/src/grep_executor/documents/rank.rs",
                "crates/aft-index/src/grep_executor/documents/scope.rs",
                "crates/aft-index/src/grep_executor/documents/visit.rs",
                "crates/aft-index/src/document_list.rs",
                "crates/aft-index/src/document_list/disk.rs",
                "crates/aft-index/src/document_list/source.rs",
                "crates/aft-index/src/data_layer/runtime/documents.rs",
                "crates/aft-index/src/data_layer/runtime/documents/scans.rs",
                "crates/aft-index/src/data_layer/runtime/documents/tests.rs",
                "crates/aft-index/src/data_layer/runtime/document_vectors.rs",
                "crates/aft-index/src/data_layer/runtime/document_vectors/tests.rs",
                "crates/aft-index/src/data_layer/document_notes.rs",
                "crates/aft-index/src/document_plane.rs",
                "crates/aft-index/src/document_plane/disk.rs",
                "crates/aft-index/src/document_plane/upkeep.rs",
                "crates/aft-index/src/document_plane/tests.rs",
                "crates/aft-index/src/document_inference.rs",
                "crates/aft-index/src/document_inference_tests.rs",
                "crates/aft-index/src/document_models.rs",
                "crates/aft-index/src/grep_executor/git_exclude.rs",
                "crates/aft-index/src/grep_executor/walk_coverage.rs",
                "crates/aft-index/src/search_index/file_scan.rs",
                "crates/aft-index/src/search_index/file_scan/container_tests.rs",
                "crates/aft-index/src/search_index/indexed_glob.rs",
                "crates/aft-index/src/zero_gaps.rs",
                "crates/aft-db/src/path_filters.rs",
                "crates/aft-parse/src/parser/file_language.rs",
                "crates/aft-parse/src/callgraph_store/dispatch_type_hints.rs",
                "crates/aft-index/src/data_layer/checkout/lifetimes.rs",
                "crates/aft-index/src/data_layer/checkout/recording/build_reports.rs",
                "crates/aft-tools/src/commands/inspect/entry.rs",
                "crates/aft-inspect/src/inspect/manager/flight_lifetime.rs",
            ],
        },
        Slice {
            id: "onnx-runtime-install",
            fence: vec![FenceRule::Prefix(ORT_INSTALL_PREFIX)],
            landed_paths: vec![],
        },
    ]
}

fn workspace_root() -> PathBuf {
    crate::test_helpers::manifest_dir()
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn collect_files(root: &Path, relative_dir: &str, output: &mut BTreeSet<String>) {
    let directory = root.join(relative_dir);
    for entry in fs::read_dir(&directory)
        .unwrap_or_else(|error| panic!("read {}: {error}", directory.display()))
    {
        let path = entry.expect("directory entry").path();
        if path.is_dir() {
            let relative = path
                .strip_prefix(root)
                .expect("path below workspace")
                .to_string_lossy()
                .replace('\\', "/");
            collect_files(root, &relative, output);
        } else {
            output.insert(
                path.strip_prefix(root)
                    .expect("path below workspace")
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
    }
}

fn constraint_paths(root: &Path) -> BTreeSet<String> {
    let mut paths = BTreeSet::from([
        "crates/aft-index/src/search_b2/plan_table.rs".to_string(),
        "crates/aft-index/src/search_b2/contracts.rs".to_string(),
        "crates/aft-index/src/grep_executor/multi_path.rs".to_string(),
        "crates/aft-index/src/grep_executor/merge.rs".to_string(),
        "crates/aft-index/src/grep_executor/documents.rs".to_string(),
        "crates/aft-index/src/grep_executor/documents/rank.rs".to_string(),
        "crates/aft-index/src/grep_executor/documents/scope.rs".to_string(),
        "crates/aft-index/src/grep_executor/documents/visit.rs".to_string(),
        "crates/aft-index/src/document_list.rs".to_string(),
        "crates/aft-index/src/document_list/disk.rs".to_string(),
        "crates/aft-index/src/document_list/source.rs".to_string(),
        "crates/aft-index/src/data_layer/runtime/documents.rs".to_string(),
        "crates/aft-index/src/data_layer/runtime/documents/scans.rs".to_string(),
        "crates/aft-index/src/data_layer/runtime/documents/tests.rs".to_string(),
        "crates/aft-index/src/data_layer/runtime/document_vectors.rs".to_string(),
        "crates/aft-index/src/data_layer/runtime/document_vectors/tests.rs".to_string(),
        "crates/aft-index/src/data_layer/document_notes.rs".to_string(),
        "crates/aft-index/src/document_plane.rs".to_string(),
        "crates/aft-index/src/document_inference.rs".to_string(),
        "crates/aft-index/src/document_inference_tests.rs".to_string(),
        "crates/aft-index/src/document_models.rs".to_string(),
        "crates/aft-index/src/grep_executor/git_exclude.rs".to_string(),
        "crates/aft-index/src/grep_executor/walk_coverage.rs".to_string(),
        "crates/aft-parse/src/parser/file_language.rs".to_string(),
        "crates/aft-parse/src/callgraph_store/dispatch_type_hints.rs".to_string(),
        "crates/aft-index/src/data_layer/checkout/lifetimes.rs".to_string(),
        "crates/aft-index/src/data_layer/checkout/recording/build_reports.rs".to_string(),
        "crates/aft-tools/src/commands/inspect/entry.rs".to_string(),
        "crates/aft-inspect/src/inspect/manager/flight_lifetime.rs".to_string(),
        "crates/aft-tools/src/commands/data_search.rs".to_string(),
        "crates/aft-index/src/data_layer/meaning_query.rs".to_string(),
        "crates/aft-index/src/agent_pattern.rs".to_string(),
        "crates/aft-engine/src/parent_search/external.rs".to_string(),
        "crates/aft-tools/src/commands/semantic_search.rs".to_string(),
        "crates/aft-index/src/search_index.rs".to_string(),
        "crates/aft-index/src/search_index/exact_lane.rs".to_string(),
        "crates/aft-index/src/search_index/file_scan.rs".to_string(),
        "crates/aft-index/src/search_index/file_scan/container_tests.rs".to_string(),
        "crates/aft-index/src/search_index/indexed_glob.rs".to_string(),
        "crates/aft-index/src/zero_gaps.rs".to_string(),
        "crates/aft-index/src/search_index/path_order_held_rows_for_test.rs".to_string(),
        "crates/aft-db/src/path_filters.rs".to_string(),
        "crates/aft-subc/src/subc_tool_schemas.json".to_string(),
        "packages/opencode-plugin/src/__tests__/semantic.test.ts".to_string(),
        "packages/opencode-plugin/src/tools/semantic.ts".to_string(),
        "packages/pi-plugin/src/__tests__/semantic-renderers.test.ts".to_string(),
        "packages/pi-plugin/src/__tests__/semantic.test.ts".to_string(),
        "packages/pi-plugin/src/tools/semantic.ts".to_string(),
    ]);
    collect_files(
        root,
        "crates/aft-tools/src/commands/semantic_search",
        &mut paths,
    );
    collect_files(root, "crates/aft-index/src/search_state", &mut paths);
    collect_files(root, "crates/aft-index/src/document_plane", &mut paths);
    collect_files(root, ORT_INSTALL_PREFIX, &mut paths);
    collect_files(root, "benchmarks/aft-search/engine-fixtures", &mut paths);

    for entry in fs::read_dir(root.join("crates/aft/tests")).expect("read engine tests") {
        let path = entry.expect("engine test entry").path();
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if path.is_file() && name.starts_with("engine_") && name.ends_with(".rs") {
            paths.insert(format!("crates/aft/tests/{name}"));
        }
    }
    paths
}

fn is_b_owned(path: &str) -> bool {
    B_OWNED_EXACT.contains(&path) || path.starts_with(".github/workflows/")
}

/// Whether any path under a fence rule exists in the tree: an exact file, or
/// a prefix directory with at least one entry.
fn fence_exists(root: &Path, rule: FenceRule) -> bool {
    match rule {
        FenceRule::Exact(path) => root.join(path).exists(),
        FenceRule::Prefix(prefix) => fs::read_dir(root.join(prefix))
            .map(|mut entries| entries.next().is_some())
            .unwrap_or(false),
    }
}

fn validate_slice_map(root: &Path, slices: &[Slice]) -> Result<BTreeMap<String, String>, String> {
    let expected = constraint_paths(root);
    let mut owners = BTreeMap::new();
    let mut used_rules = BTreeSet::new();

    for path in &expected {
        let matching = slices
            .iter()
            .flat_map(|slice| {
                slice
                    .fence
                    .iter()
                    .enumerate()
                    .filter(move |(_, rule)| rule.matches(path))
                    .map(move |(index, rule)| (slice.id, index, rule.label()))
            })
            .collect::<Vec<_>>();
        if matching.len() != 1 {
            return Err(format!(
                "constraint path `{path}` has {} owners: {matching:?}",
                matching.len()
            ));
        }
        let (owner, rule_index, _) = matching[0];
        owners.insert(path.clone(), owner.to_string());
        used_rules.insert((owner, rule_index));
    }

    for slice in slices {
        for (index, rule) in slice.fence.iter().enumerate() {
            // A declared fence whose paths do not exist yet (an unlanded
            // slice) is not outside the union; only a fence that exists in
            // the tree and is unclaimed by the constraints is.
            let fence_exists_in_tree = fence_exists(root, *rule);
            if !used_rules.contains(&(slice.id, index)) && fence_exists_in_tree {
                return Err(format!(
                    "slice `{}` fence `{}` is outside the constraints union",
                    slice.id,
                    rule.label()
                ));
            }
        }
        for path in &slice.landed_paths {
            if !slice.fence.iter().any(|rule| rule.matches(path)) {
                return Err(format!(
                    "slice `{}` landed `{path}` outside its fence",
                    slice.id
                ));
            }
            if !expected.contains(*path) {
                return Err(format!(
                    "slice `{}` landed `{path}` outside the constraints union",
                    slice.id
                ));
            }
            if is_b_owned(path) {
                return Err(format!("slice `{}` touched B-owned `{path}`", slice.id));
            }
        }
    }

    // Every constraint path is either landed by one slice or owned by the
    // fence of a slice that is settled but not yet on main (an unlanded
    // slice owns its paths by declaration; landing is by inventory).
    let mut landed = slices
        .iter()
        .flat_map(|slice| slice.landed_paths.iter().copied())
        .collect::<BTreeSet<_>>();
    for slice in slices.iter().filter(|slice| slice.landed_paths.is_empty()) {
        for path in expected.iter() {
            if slice.fence.iter().any(|rule| rule.matches(path)) {
                landed.insert(path.as_str());
            }
        }
    }
    let expected_refs = expected.iter().map(String::as_str).collect::<BTreeSet<_>>();
    if landed != expected_refs {
        return Err(format!(
            "slice landing inventory differs from constraints; missing={:?}, extra={:?}",
            expected_refs.difference(&landed).collect::<Vec<_>>(),
            landed.difference(&expected_refs).collect::<Vec<_>>()
        ));
    }

    Ok(owners)
}

#[test]
fn campaign_a_fences_are_disjoint_exhaustive_and_respected() {
    let root = workspace_root();
    let slices = slices();
    let owners = validate_slice_map(&root, &slices).expect("valid Campaign A slice ownership");

    assert_eq!(owners.len(), constraint_paths(&root).len());
    assert!(owners.keys().all(|path| !is_b_owned(path)));
    assert!(
        !root.join(RANKING_DIRECTORY).exists(),
        "{RANKING_DIRECTORY} must not exist"
    );
}

#[test]
fn semantic_stage_modules_have_one_owner_and_the_first_slice_owns_the_seam() {
    let root = workspace_root();
    let slices = slices();
    let owners = validate_slice_map(&root, &slices).expect("valid Campaign A slice ownership");

    let modules = constraint_paths(&root)
        .into_iter()
        .filter(|path| {
            path.starts_with(SEMANTIC_MODULE_PREFIX) || path.starts_with(SEARCH_STATE_PREFIX)
        })
        .collect::<BTreeSet<_>>();
    assert_eq!(
        modules.len(),
        74,
        "every semantic lane/stage module is inventoried"
    );
    for module in modules {
        assert!(
            owners.contains_key(&module),
            "module `{module}` has no owner"
        );
    }

    for seam_path in SEAM_PATHS {
        assert_eq!(
            owners.get(*seam_path).map(String::as_str),
            Some(FIRST_SLICE)
        );
        let touching_slices = slices
            .iter()
            .filter(|slice| slice.landed_paths.contains(seam_path))
            .map(|slice| slice.id)
            .collect::<Vec<_>>();
        assert_eq!(
            touching_slices,
            [FIRST_SLICE],
            "`{seam_path}` was not landed once"
        );
    }
}

#[test]
fn campaign_b_deletion_case_leaves_the_engine_harness_self_contained() {
    let root = workspace_root();
    let slices = slices();
    validate_slice_map(&root, &slices).expect("valid Campaign A slice ownership");
    let projected_a_only_checkout = constraint_paths(&root);

    assert!(
        projected_a_only_checkout
            .iter()
            .all(|path| !is_b_owned(path)),
        "the A-only engine gate must remain complete after B-owned paths are deleted"
    );
    assert!(projected_a_only_checkout
        .iter()
        .any(|path| path.starts_with(ENGINE_FIXTURE_PREFIX)));
    assert!(projected_a_only_checkout
        .iter()
        .any(|path| path.starts_with(ENGINE_TEST_PREFIX)));

    for path in projected_a_only_checkout
        .iter()
        .filter(|path| path.starts_with(ENGINE_FIXTURE_PREFIX) && path.ends_with(".json"))
    {
        let text = fs::read_to_string(root.join(path))
            .unwrap_or_else(|error| panic!("read engine fixture `{path}`: {error}"));
        serde_json::from_str::<serde_json::Value>(&text)
            .unwrap_or_else(|error| panic!("parse engine fixture `{path}`: {error}"));
    }

    for path in projected_a_only_checkout
        .iter()
        .filter(|path| *path != AUDIT_PATH && root.join(path).is_file())
    {
        let text = fs::read_to_string(root.join(path))
            .unwrap_or_else(|error| panic!("read Campaign A input `{path}`: {error}"));
        for forbidden in B_OWNED_EXACT {
            assert!(
                !text.contains(forbidden),
                "Campaign A input `{path}` depends on deleted B-owned path `{forbidden}`"
            );
        }
        assert!(
            !text.contains("search-quality-gate"),
            "Campaign A input `{path}` waits on the deleted B-owned workflow"
        );
    }
}

#[test]
fn audit_rejects_an_out_of_fence_landing() {
    let root = workspace_root();
    let mut slices = slices();
    slices[0]
        .landed_paths
        .push("crates/aft-index/src/semantic_index.rs");
    let error = validate_slice_map(&root, &slices).expect_err("out-of-fence landing must fail");
    assert!(error.contains("outside its fence"));
}

#[test]
fn audit_rejects_overlapping_fences() {
    let root = workspace_root();
    let mut slices = slices();
    slices.last_mut().unwrap().fence.push(FenceRule::Exact(
        "crates/aft-tools/src/commands/semantic_search/comparator.rs",
    ));
    let error = validate_slice_map(&root, &slices).expect_err("overlapping fence must fail");
    assert!(error.contains("2 owners"));
}

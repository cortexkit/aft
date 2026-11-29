use crate::data_layer::checkout::composed_checks;
use crate::inspect::InspectEntryPoints;

macro_rules! checkout_case {
    ($case:ident) => {
        #[test]
        fn $case() {
            composed_checks::$case(&InspectEntryPoints);
        }
    };
}

checkout_case!(memory_figure_read_side_allocations_advance_the_checkout_epoch);
checkout_case!(folding_published_changes_answers_as_before_and_as_a_cold_build);
checkout_case!(a_checkout_that_stopped_publishing_is_folded_on_its_behalf);
checkout_case!(an_edit_updates_the_call_graph_without_a_rebuild);
checkout_case!(a_built_checkout_answers_text_and_call_graph_queries_and_survives_a_restart);

#[test]
fn streamed_dead_code_detects_per_file_export_mismatch() {
    aft_index::data_layer::dead_code_stream_tests::streamed_dead_code_detects_per_file_export_mismatch(&crate::inspect::InspectEntryPoints);
}

#[test]
fn streamed_dead_code_detects_cross_file_call_mismatch() {
    aft_index::data_layer::dead_code_stream_tests::streamed_dead_code_detects_cross_file_call_mismatch(&crate::inspect::InspectEntryPoints);
}

#[test]
fn streamed_dead_code_drops_full_files_independent_of_file_count() {
    aft_index::data_layer::dead_code_stream_tests::streamed_dead_code_drops_full_files_independent_of_file_count(&crate::inspect::InspectEntryPoints);
}

#[cfg(feature = "test-hooks")]
#[test]
fn streamed_dead_code_artifact_matches_snapshot_json_bytes() {
    aft_index::data_layer::dead_code_stream_tests::streamed_dead_code_artifact_matches_snapshot_json_bytes(&crate::inspect::InspectEntryPoints);
}

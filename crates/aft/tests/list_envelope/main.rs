#[path = "../helpers/context_storage.rs"]
mod context_storage;

#[cfg(unix)]
use list_envelope_bash::test_helpers;
#[cfg(not(unix))]
#[path = "../helpers/manifest_dir.rs"]
mod test_helpers;

mod list_cut_guard;
#[path = "../helpers/list_cut_item.rs"]
mod list_cut_item;

#[path = "../list_envelope_bash.rs"]
mod list_envelope_bash;
#[path = "../list_envelope_callgraph.rs"]
mod list_envelope_callgraph;
#[path = "../list_envelope_conformance/main.rs"]
mod list_envelope_conformance;
#[path = "../list_envelope_core/main.rs"]
mod list_envelope_core;
#[path = "../list_envelope_drift_guard.rs"]
mod list_envelope_drift_guard;
#[path = "../list_envelope_glob.rs"]
mod list_envelope_glob;
#[path = "../list_envelope_grep.rs"]
mod list_envelope_grep;
#[path = "../list_envelope_inspect.rs"]
mod list_envelope_inspect;
#[path = "../list_envelope_mutation_matrix.rs"]
mod list_envelope_mutation_matrix;
#[path = "../list_envelope_outline.rs"]
mod list_envelope_outline;
#[path = "../list_envelope_search.rs"]
mod list_envelope_search;
#[path = "../list_envelope_trace.rs"]
mod list_envelope_trace;

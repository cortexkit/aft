//! Project indexes, search execution, and filesystem watchers.

#[cfg(test)]
#[global_allocator]
static TEST_ALLOCATOR: aft_base::test_allocations::CountingAllocator =
    aft_base::test_allocations::CountingAllocator;

// Keep local module paths for implementations shared with the lower crates.
#[cfg(any(test, feature = "test-support"))]
use aft_base::search_hot_path_measurements as search_test_counts;
#[allow(unused_imports)]
use aft_base::*;
use aft_db::{db, fs_lock, path_identity, persisted_format, root_identity, write_ledger};
#[cfg(test)]
use aft_edit::imports;
use aft_edit::{edit, format};
use aft_parse::{callgraph, callgraph_extractor, parser};

pub mod agent_pattern;
pub mod callgraph_store;
pub mod calls;
pub mod data_layer;
pub mod document_inference;
pub mod document_list;
mod document_models;
pub mod document_plane;
pub mod feature_status;
pub mod git_index_reader;
pub mod grammar;
pub mod grep_executor;
#[doc(hidden)]
pub mod large_read;
pub mod list_surfaces;
pub mod local_embed;
#[doc(hidden)]
pub mod luau;
pub mod memory_census;
mod model_download;
mod ort_install;
#[cfg(any(target_os = "linux", windows))]
pub mod scan_models;
pub use ort_install::managed::{with_install_lock, MANAGED_RUNTIME_MARKER};
pub mod ort_pin;
pub mod query_shape;
pub mod scan_page_model;
pub mod search_b2;
pub mod search_index;
pub mod search_state;
pub mod semantic_admission;
pub mod semantic_index;
pub mod synapse_embed;
pub mod url_fetch;
#[doc(hidden)]
pub mod watcher_backend;
pub mod watcher_filter;
#[doc(hidden)]
pub mod zero_gaps;

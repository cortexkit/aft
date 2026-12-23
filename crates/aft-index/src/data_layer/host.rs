//! The runtime facts used by index queries and background index work.

use crate::config::{Config, SemanticBackendConfig};
use crate::data_layer::checkout::CheckoutView;
pub use crate::data_layer::parent::ChildCheckouts;
pub use crate::data_layer::runtime::DataCheckout;
use crate::data_layer::status::{EmbeddingBackendHealthSnapshot, SemanticIndexStatus};
use crate::data_layer::surfaces::{DataCheckoutProbe, Withheld};
use crate::executor::RootMaintenanceExecutor;
use crate::parser::SharedSymbolCache;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// The text checkout available to serve a query at the moment it chooses a source.
pub enum TextView {
    Ready(TextSource),
    Building,
    Unavailable,
}

/// A ready text view and the checkout that owns its maintenance.
#[derive(Clone)]
pub struct TextSource {
    pub view: CheckoutView,
    pub checkout: Arc<DataCheckout>,
}

/// Under which circumstances a root's watcher reports every change. Two equal
/// values mean that the same watcher ran the whole time between them, lost
/// no event, and that neither the root's configuration nor the ignore rules
/// it loaded changed.
#[derive(Clone, Debug)]
pub struct WatcherCoverage {
    /// The watcher itself: no other one has the same flag.
    #[doc(hidden)]
    pub watcher: Arc<std::sync::atomic::AtomicBool>,
    /// Its count of lost events and changed ignore rules.
    #[doc(hidden)]
    pub breaks: u64,
    /// The generation of the ignore rules it applies.
    #[doc(hidden)]
    pub rules: u64,
    /// The root's configure generation, which an unbind changes too.
    #[doc(hidden)]
    pub configured: u64,
}

impl PartialEq for WatcherCoverage {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.watcher, &other.watcher)
            && (self.breaks, self.rules, self.configured)
                == (other.breaks, other.rules, other.configured)
    }
}

pub type ExternalMemberCheck<'a> = Box<dyn Fn(&Path, bool) -> bool + 'a>;

/// Runtime-owned state, exposed without giving the index an application context.
pub trait IndexHost: Send + Sync {
    fn probe_data_checkout(&self) -> Option<DataCheckoutProbe>;
    fn data_checkout(&self) -> Option<Arc<DataCheckout>>;
    fn text_view(&self) -> TextView;
    fn watcher_gap_pending(&self) -> bool {
        false
    }
    /// Counts a configure of this root that succeeded, and returns the new
    /// count.
    fn note_configured(&self) -> u64 {
        0
    }
    /// How many configures of this root have succeeded.
    fn configures(&self) -> u64 {
        0
    }
    /// How the root's watcher covers it now, or `None` when changes can go
    /// unreported: no watcher runs, or a gap in its reports is still open.
    fn watcher_coverage(&self) -> Option<WatcherCoverage> {
        None
    }
    fn data_meaning_config(&self) -> Option<SemanticBackendConfig>;
    fn data_layer_withheld(&self) -> Option<Withheld>;
    fn data_layer_serves_meaning(&self) -> bool;
    fn canonical_cache_root_opt(&self) -> Option<PathBuf>;
    fn storage_dir(&self) -> PathBuf;
    fn data_executor(&self) -> Option<RootMaintenanceExecutor>;
    fn data_children(&self) -> &ChildCheckouts;
    fn config(&self) -> Arc<Config>;
    fn explicit_task_artifacts(&self, session: &str, root: &Path) -> Option<Vec<PathBuf>>;
    fn external_grep_member_check<'a>(
        &'a self,
        request: &'a str,
        session: &'a str,
        resolved_root: Option<&Path>,
    ) -> ExternalMemberCheck<'a>;
    fn note_view_load_failure(&self, plane: &'static str, error: &str);
    fn cache_unavailable_reason(&self) -> Option<String>;
    fn artifact_identity_provisional_reason(&self) -> Option<String>;
    fn cache_dir(&self) -> PathBuf;
    fn cached_artifact_cache_key(&self, root: &Path) -> Option<String>;
    fn semantic_building(&self) -> bool;
    fn semantic_building_now(&self) -> bool;
    /// `None` means the status is being updated.
    fn try_semantic_index_status(&self) -> Option<SemanticIndexStatus>;
    /// `None` means the resident index is being updated.
    fn try_semantic_index_resident(&self) -> Option<bool>;
    /// Also reports an in-progress build while its event receiver is locked.
    fn semantic_build_in_progress(&self) -> bool;
    fn try_semantic_backend_health_snapshot(&self) -> Option<EmbeddingBackendHealthSnapshot>;
    /// The snapshot reported separately by the root's callgraph memory accounting.
    /// Its shared allocation must not also be counted as index memory.
    fn callgraph_projection(&self) -> Option<Arc<super::dead_code_snapshot::CallgraphSnapshot>>;
    /// The parser-owned cache used to prewarm symbols.
    fn symbol_cache(&self) -> SharedSymbolCache;
    /// When that cache is prewarmed.
    fn symbol_prewarm(&self) -> &Arc<super::outline::SymbolPrewarm>;
}

impl<T: IndexHost + ?Sized> IndexHost for Arc<T> {
    fn probe_data_checkout(&self) -> Option<DataCheckoutProbe> {
        (**self).probe_data_checkout()
    }
    fn data_checkout(&self) -> Option<Arc<DataCheckout>> {
        (**self).data_checkout()
    }
    fn text_view(&self) -> TextView {
        (**self).text_view()
    }
    fn watcher_gap_pending(&self) -> bool {
        (**self).watcher_gap_pending()
    }
    fn note_configured(&self) -> u64 {
        (**self).note_configured()
    }
    fn configures(&self) -> u64 {
        (**self).configures()
    }
    fn watcher_coverage(&self) -> Option<WatcherCoverage> {
        (**self).watcher_coverage()
    }
    fn data_meaning_config(&self) -> Option<SemanticBackendConfig> {
        (**self).data_meaning_config()
    }
    fn data_layer_withheld(&self) -> Option<Withheld> {
        (**self).data_layer_withheld()
    }
    fn data_layer_serves_meaning(&self) -> bool {
        (**self).data_layer_serves_meaning()
    }
    fn canonical_cache_root_opt(&self) -> Option<PathBuf> {
        (**self).canonical_cache_root_opt()
    }
    fn storage_dir(&self) -> PathBuf {
        (**self).storage_dir()
    }
    fn data_executor(&self) -> Option<RootMaintenanceExecutor> {
        (**self).data_executor()
    }
    fn data_children(&self) -> &ChildCheckouts {
        (**self).data_children()
    }
    fn config(&self) -> Arc<Config> {
        (**self).config()
    }
    fn explicit_task_artifacts(&self, session: &str, root: &Path) -> Option<Vec<PathBuf>> {
        (**self).explicit_task_artifacts(session, root)
    }
    fn external_grep_member_check<'a>(
        &'a self,
        request: &'a str,
        session: &'a str,
        resolved_root: Option<&Path>,
    ) -> ExternalMemberCheck<'a> {
        (**self).external_grep_member_check(request, session, resolved_root)
    }
    fn note_view_load_failure(&self, plane: &'static str, error: &str) {
        (**self).note_view_load_failure(plane, error)
    }
    fn cache_unavailable_reason(&self) -> Option<String> {
        (**self).cache_unavailable_reason()
    }
    fn artifact_identity_provisional_reason(&self) -> Option<String> {
        (**self).artifact_identity_provisional_reason()
    }
    fn cache_dir(&self) -> PathBuf {
        (**self).cache_dir()
    }
    fn cached_artifact_cache_key(&self, root: &Path) -> Option<String> {
        (**self).cached_artifact_cache_key(root)
    }
    fn semantic_building(&self) -> bool {
        (**self).semantic_building()
    }
    fn semantic_building_now(&self) -> bool {
        (**self).semantic_building_now()
    }
    fn try_semantic_index_status(&self) -> Option<SemanticIndexStatus> {
        (**self).try_semantic_index_status()
    }
    fn try_semantic_index_resident(&self) -> Option<bool> {
        (**self).try_semantic_index_resident()
    }
    fn semantic_build_in_progress(&self) -> bool {
        (**self).semantic_build_in_progress()
    }
    fn try_semantic_backend_health_snapshot(&self) -> Option<EmbeddingBackendHealthSnapshot> {
        (**self).try_semantic_backend_health_snapshot()
    }
    fn callgraph_projection(&self) -> Option<Arc<super::dead_code_snapshot::CallgraphSnapshot>> {
        (**self).callgraph_projection()
    }
    fn symbol_cache(&self) -> SharedSymbolCache {
        (**self).symbol_cache()
    }
    fn symbol_prewarm(&self) -> &Arc<super::outline::SymbolPrewarm> {
        (**self).symbol_prewarm()
    }
}

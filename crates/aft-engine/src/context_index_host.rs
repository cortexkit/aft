//! Runtime implementations of the index and read-policy interfaces.

use super::*;
use crate::data_layer::callgraph_query_host::CallgraphQueryHost;
use crate::data_layer::checkout::PlaneStatus;
use crate::data_layer::host::{IndexHost, TextSource, TextView};
use crate::read_policy::ReadPolicy;

/// The root's configures, as the data layer follows them.
#[derive(Default)]
pub(super) struct DataLayerConfigures {
    /// The configure generation the data layer followed last.
    followed: AtomicU64,
    /// Configures that succeeded, those that changed nothing included.
    succeeded: AtomicU64,
}

impl DataLayerConfigures {
    /// Notes that the data layer follows configure `generation`. Returns
    /// whether it did not already.
    pub(super) fn follow(&self, generation: u64) -> bool {
        self.followed.swap(generation, Ordering::AcqRel) != generation
    }
}

impl IndexHost for AppContext {
    fn external_grep_member_check<'a>(
        &'a self,
        request: &'a str,
        session: &'a str,
        resolved_root: Option<&Path>,
    ) -> crate::data_layer::host::ExternalMemberCheck<'a> {
        use crate::access_policy::{AccessDecision, AccessOperation, AskRoute};

        let policy = self.access_policy(request);
        let route = crate::access_policy::current_ask_route();
        let grants = match &route {
            AskRoute::Plugin { once, .. }
            | AskRoute::Consent { once, .. }
            | AskRoute::Elicitation { once } => once.as_slice(),
            _ => &[],
        }
        .to_vec();
        let legacy_allow = matches!(route, AskRoute::Lowered);
        let registered = resolved_root.map(|root| {
            let root = crate::path_identity::normalize_path(root);
            let files: std::collections::HashSet<_> =
                aft_base::live_db_files::registered_files_under(&root)
                    .into_iter()
                    .collect();
            (root, files)
        });
        let settled = self
            .unrestored_launch_grants(request)
            .is_ok_and(|grants| grants.is_empty());
        Box::new(move |path, single_name| {
            let Ok(policy) = &policy else { return false };
            let identity = crate::path_identity::normalize_path(path);
            if single_name
                && settled
                && registered.as_ref().is_some_and(|(root, files)| {
                    identity.starts_with(root) && !files.contains(&identity)
                })
                && !aft_base::task_temp_reads::is_scratch(&identity)
            {
                match self.path_only_read_decision(request, policy, &identity) {
                    Some(AccessDecision::Allow) => return true,
                    Some(AccessDecision::Deny(_)) => return false,
                    Some(AccessDecision::Ask) => {
                        return legacy_allow
                            || grants
                                .iter()
                                .any(|grant| grant.covers(AccessOperation::Read, &identity));
                    }
                    None => {}
                }
            }
            // Some rules depend on what the path opens or which session owns
            // the file rather than on the spelling of its name.
            crate::bounded_io::with_private_read_diagnostics(|| {
                self.validate_index_member(
                    request,
                    session,
                    path,
                    crate::context::WorkerSearchTool::Grep,
                )
                .is_ok()
            })
        })
    }
    fn probe_data_checkout(&self) -> Option<crate::data_layer::surfaces::DataCheckoutProbe> {
        self.probe_data_checkout()
    }
    fn data_checkout(&self) -> Option<Arc<crate::data_layer::runtime::DataCheckout>> {
        self.data_checkout()
    }
    fn text_view(&self) -> TextView {
        if self.watcher_gap_pending() {
            return TextView::Unavailable;
        }
        let Some(checkout) = self.data_checkout() else {
            return TextView::Unavailable;
        };
        let (status, view) = checkout.checkout().status_view();
        match (status.text, view) {
            (PlaneStatus::Ready, Some(view)) => TextView::Ready(TextSource { view, checkout }),
            // Comparing the checkout with its files failed too often, so no
            // retry is under way and "building" would be wrong. Reading the
            // failure also asks for one more try.
            (PlaneStatus::Building { .. }, _) if checkout.comparison_failure().is_some() => {
                TextView::Unavailable
            }
            (PlaneStatus::Building { .. }, _) => TextView::Building,
            _ => TextView::Unavailable,
        }
    }
    fn watcher_gap_pending(&self) -> bool {
        AppContext::watcher_gap_pending(self)
    }
    fn note_configured(&self) -> u64 {
        self.data_layer_configures
            .succeeded
            .fetch_add(1, Ordering::AcqRel)
            + 1
    }
    fn configures(&self) -> u64 {
        self.data_layer_configures.succeeded.load(Ordering::Acquire)
    }
    fn watcher_coverage(&self) -> Option<crate::data_layer::host::WatcherCoverage> {
        self.watcher_coverage()
    }
    fn data_meaning_config(&self) -> Option<crate::config::SemanticBackendConfig> {
        self.data_meaning_config()
    }
    fn data_layer_withheld(&self) -> Option<crate::data_layer::surfaces::Withheld> {
        self.data_layer_withheld()
    }
    fn data_layer_serves_meaning(&self) -> bool {
        self.data_layer_serves_meaning()
    }
    fn canonical_cache_root_opt(&self) -> Option<PathBuf> {
        self.canonical_cache_root_opt()
    }
    fn storage_dir(&self) -> PathBuf {
        self.storage_dir()
    }
    fn data_executor(&self) -> Option<crate::executor::RootMaintenanceExecutor> {
        self.data_executor()
    }
    fn data_children(&self) -> &crate::data_layer::parent::ChildCheckouts {
        self.data_children()
    }
    fn config(&self) -> Arc<Config> {
        self.config()
    }
    fn explicit_task_artifacts(&self, session: &str, root: &Path) -> Option<Vec<PathBuf>> {
        self.bash_background()
            .explicit_task_artifacts(session, root)
    }
    fn note_view_load_failure(&self, plane: &'static str, error: &str) {
        self.note_view_load_failure(plane, error)
    }
    fn cache_unavailable_reason(&self) -> Option<String> {
        self.cache_unavailable_reason()
    }
    fn artifact_identity_provisional_reason(&self) -> Option<String> {
        self.artifact_identity_provisional_reason()
    }
    fn cache_dir(&self) -> PathBuf {
        self.cache_dir()
    }
    fn cached_artifact_cache_key(&self, root: &Path) -> Option<String> {
        self.cached_artifact_cache_key(root)
    }
    fn semantic_building(&self) -> bool {
        matches!(
            &*self
                .semantic_index_status()
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            SemanticIndexStatus::Building { .. }
        )
    }
    fn semantic_building_now(&self) -> bool {
        self.semantic_index_status()
            .try_read()
            .is_ok_and(|status| matches!(&*status, SemanticIndexStatus::Building { .. }))
    }
    fn try_semantic_index_status(&self) -> Option<SemanticIndexStatus> {
        match self.semantic_index_status().try_read() {
            Ok(guard) => Some(guard.clone()),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => Some(poisoned.into_inner().clone()),
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
    fn try_semantic_index_resident(&self) -> Option<bool> {
        match self.semantic_index().try_read() {
            Ok(guard) => Some(guard.is_some()),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => {
                Some(poisoned.into_inner().is_some())
            }
            Err(std::sync::TryLockError::WouldBlock) => None,
        }
    }
    fn semantic_build_in_progress(&self) -> bool {
        self.semantic_index_rx()
            .try_lock()
            .is_none_or(|rx| rx.is_some())
    }
    fn try_semantic_backend_health_snapshot(&self) -> Option<EmbeddingBackendHealthSnapshot> {
        self.try_semantic_backend_health_snapshot()
    }
    fn callgraph_projection(
        &self,
    ) -> Option<Arc<crate::data_layer::dead_code_snapshot::CallgraphSnapshot>> {
        self.inspect_manager().try_callgraph_projection_snapshot()
    }
    fn symbol_cache(&self) -> SharedSymbolCache {
        self.symbol_cache()
    }
    fn symbol_prewarm(&self) -> &Arc<crate::data_layer::outline::SymbolPrewarm> {
        &self.symbol_prewarm
    }
}

impl ReadPolicy for AppContext {
    fn validate_read_path(
        &self,
        request: &str,
        session: &str,
        path: &Path,
    ) -> Result<PathBuf, crate::protocol::Response> {
        self.validate_read_path(request, session, path)
    }
    fn root_too_broad(&self) -> bool {
        self.root_too_broad()
    }
    fn is_home_root(&self) -> bool {
        self.is_home_root()
    }
}

impl CallgraphQueryHost for AppContext {
    fn callgraph_path_is_ignored(&self, path: &Path) -> bool {
        self.gitignore().is_some_and(|matcher| {
            matcher
                .matched_path_or_any_parents(&path, false)
                .is_ignore()
        })
    }

    fn note_callgraph_query(&self, tool: &str, service_ms: u64, status: &str) {
        self.note_index_query(
            crate::logging::IndexPlane::Callgraph,
            tool,
            service_ms,
            status,
        );
    }

    fn is_worktree_bridge(&self) -> bool {
        self.is_worktree_bridge()
    }

    fn has_callgraph_project_root(&self) -> bool {
        self.callgraph_project_root().is_some()
    }
}

#[doc(hidden)]
pub struct SearchReadPolicy<'a> {
    context: &'a AppContext,
    tool: WorkerSearchTool,
}

impl AppContext {
    /// A full bind timed out under exclusive admission. A topology timeout
    /// can coincide with a configure memo hit. Keep the reader key, but don't
    /// let the next bind reuse that memo or rescan into the old family store.
    #[doc(hidden)]
    pub fn forget_unverified_git_binding(&self, storage: &Path, canonical: &Path, raw: &Path) {
        {
            let mut verified = self.configure_artifact_cache_keys.lock();
            for root in [canonical, raw] {
                verified.remove(&(storage.to_path_buf(), root.to_path_buf()));
            }
        }
        let mut slot = self.data_checkout.lock();
        if !self.data_checkout_pinned.load(Ordering::Acquire) {
            let retired = slot.take();
            drop(slot);
            drop(retired);
        }
    }

    #[doc(hidden)]
    pub fn search_read_policy(&self, tool: WorkerSearchTool) -> SearchReadPolicy<'_> {
        SearchReadPolicy {
            context: self,
            tool,
        }
    }
}

impl ReadPolicy for SearchReadPolicy<'_> {
    fn validate_read_path(
        &self,
        request: &str,
        session: &str,
        path: &Path,
    ) -> Result<PathBuf, crate::protocol::Response> {
        self.context
            .validate_search_path(request, session, path, self.tool)
    }
    fn root_too_broad(&self) -> bool {
        self.context.root_too_broad()
    }
    fn is_home_root(&self) -> bool {
        self.context.is_home_root()
    }
}

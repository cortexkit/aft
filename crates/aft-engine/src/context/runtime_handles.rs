use super::*;
use aft_base::settings_approval::SettingsApproval;
use aft_base::settings_notes::Outlet;

#[derive(Default)]
pub(super) struct WatcherGap {
    // Odd epochs are unverified. A delayed rescan clears only its own epoch.
    epoch: AtomicU64,
    // The first standalone watcher's scan never withholds published views.
    pub(super) standalone_reconcile: AtomicBool,
    #[cfg(any(test, feature = "test-support"))]
    cleared: tokio::sync::Notify,
}

/// What this process knows about its connection to the CortexKit service.
#[derive(Default)]
pub(super) struct SubcConnection {
    file: parking_lot::RwLock<Option<PathBuf>>,
    settings_approval: parking_lot::RwLock<Option<Arc<dyn SettingsApproval>>>,
    settings_notes: parking_lot::RwLock<Option<Arc<dyn Outlet>>>,
    ignored_project_settings: parking_lot::Mutex<HashSet<PathBuf>>,
}

impl App {
    pub(crate) fn history_roots(&self) -> &crate::config_live::history_runtime::HistoryRoots {
        &self.history_roots
    }

    /// Keep the notice claimed even when a project actor is released and rebound.
    pub fn claim_ignored_project_settings_notice(&self, root: &Path) -> bool {
        self.subc_connection
            .ignored_project_settings
            .lock()
            .insert(root.to_path_buf())
    }

    /// Set by the module connection for as long as it lasts.
    #[doc(hidden)]
    pub fn set_settings_approval(&self, approval: Option<Arc<dyn SettingsApproval>>) {
        *self.subc_connection.settings_approval.write() = approval;
    }

    /// The service's answer to whether settings approval is on. `None` without
    /// a connection to a service that can tell.
    #[doc(hidden)]
    pub fn settings_approval(&self) -> Option<Arc<dyn SettingsApproval>> {
        self.subc_connection.settings_approval.read().clone()
    }

    /// Set by the module connection for as long as it lasts, if the service
    /// takes notes about who changed a settings file.
    #[doc(hidden)]
    pub fn set_settings_notes(&self, outlet: Option<Arc<dyn Outlet>>) {
        *self.subc_connection.settings_notes.write() = outlet;
    }

    /// Where notes about changed settings files go. `None` when nobody takes
    /// them.
    #[doc(hidden)]
    pub fn settings_notes(&self) -> Option<Arc<dyn Outlet>> {
        self.subc_connection.settings_notes.read().clone()
    }

    #[doc(hidden)]
    pub fn install_provider_vault(&self, vault: aft_base::provider_vault::ProviderVault) {
        let _ = self.provider_vault.set(vault);
    }

    #[doc(hidden)]
    pub fn set_subc_connection_file(&self, path: PathBuf) {
        *self.subc_connection.file.write() = Some(path);
    }

    #[doc(hidden)]
    pub fn subc_connection_file(&self) -> Option<PathBuf> {
        self.subc_connection.file.read().clone()
    }
}

pub(super) fn configure_background_scope(registry: &BgTaskRegistry, app: &App, config: &Config) {
    registry.configure_task_scope_runtime(
        app.subc_connection_file().is_some(),
        Duration::from_secs(config.bash.linux_scope_max_runtime_secs),
    );
}

pub(super) fn new_background_registry(
    progress_sender: SharedProgressSender,
    app: &App,
    config: &Config,
) -> BgTaskRegistry {
    let registry = BgTaskRegistry::with_local_secret_masks(
        progress_sender,
        Arc::clone(&app.local_secret_masks),
    );
    registry.set_local_secret_scrubbing(aft_net::local_secret::setting::enabled(config));
    configure_background_scope(&registry, app, config);
    registry
}

pub(super) fn history_stores(app: &App, config: &Config) -> (BackupStore, CheckpointStore) {
    #[cfg(any(test, feature = "test-support"))]
    let mut backup = if app.has_isolated_test_storage() {
        BackupStore::new_for_unit_test()
    } else {
        BackupStore::new()
    };
    #[cfg(not(any(test, feature = "test-support")))]
    let mut backup = BackupStore::new();
    let storage = crate::storage_path::storage_dir(config.storage_dir.as_deref());
    let mut checkpoints = CheckpointStore::for_storage(storage);
    if let Some(connection_file) = app.subc_connection_file() {
        let registry =
            Arc::new(aft_edit::agent_data::transport::EntorhinalRegistry::for_aft(connection_file));
        backup.set_portable_registry(registry.clone());
        checkpoints.set_portable_registry(registry);
    }
    (backup, checkpoints)
}

impl AppContext {
    /// Publish a complete bind, then refresh which language servers apply on
    /// a worker so a large project's applicability scan cannot delay its ack.
    pub fn set_config(&self, config: Config) {
        let previous_root = self.config_unpinned().project_root.clone();
        // A live reload must not retry a candidate built before a newer bind.
        // Mark the bind within the publication lock, alongside the config swap.
        let _ = self.publish_config(
            |_| {
                self.config_live.note_full_config_publication();
                Some(config)
            },
            true,
        );
        let config = self.config();
        let root_changed = previous_root.as_deref() != config.project_root.as_deref();
        self.refresh_applicability_for_config(config, root_changed);
        self.note_request();
    }

    pub(crate) fn publish_config_after_check(
        &self,
        expected: &Arc<Config>,
        next: Config,
        check: impl FnOnce() -> bool,
    ) -> Option<Arc<Config>> {
        self.publish_config(
            |current| (Arc::ptr_eq(expected, current) && check()).then_some(next),
            false,
        )
    }

    /// Run a commit only while its config candidate is still current, without
    /// holding the config reader lock across the durable write.
    pub(crate) fn while_config_current<R>(
        &self,
        expected: &Arc<Config>,
        run: impl FnOnce() -> R,
    ) -> Option<R> {
        let _publication = self.config_publication.lock();
        Arc::ptr_eq(expected, &self.config_unpinned()).then(run)
    }

    /// Route teardown must not wait for a request holding the backup mutex.
    pub fn release_backup_session_in_background(
        self: &Arc<Self>,
        session: String,
    ) -> std::thread::JoinHandle<()> {
        let ctx = Arc::clone(self);
        std::thread::spawn(move || ctx.backup.lock().release_session_memory(&session))
    }

    pub(crate) fn checkpoint_namespace_request(
        &self,
    ) -> &crate::checkpoint::CheckpointNamespaceRequest {
        &self.checkpoint_namespace_request
    }

    /// Select the checkpoint namespace without I/O or a store lock. Moving
    /// pre-configure checkpoints stays with the store's next operation.
    pub fn request_checkpoint_namespace(
        &self,
        storage_dir: PathBuf,
        harness: crate::harness::Harness,
    ) {
        self.checkpoint_namespace_request
            .request(storage_dir, harness);
    }

    pub fn project_permission_connection(&self) -> Option<PathBuf> {
        self.app()
            .subc_connection_file()
            .or_else(crate::gh_shim::configured_connection_file)
    }

    pub fn project_permission_lookup(
        &self,
        path: &Path,
    ) -> aft_base::project_permission::ProjectLookup {
        aft_edit::agent_data::permission_projects::lookup(
            self.project_permission_connection(),
            path,
        )
    }

    pub fn bash_background(&self) -> &BgTaskRegistry {
        &self.bash_background
    }

    pub fn watcher_runtime_matches(&self, root: &Path, gitignore_generation: u64) -> bool {
        let _runtime_guard = self.watcher_runtime_lock.lock();
        let thread_live = self
            .watcher_thread
            .lock()
            .as_ref()
            .is_some_and(|runtime| !runtime.is_finished());
        thread_live
            && self.watcher_rx.lock().is_some()
            && self
                .watcher_runtime_identity
                .lock()
                .as_ref()
                .is_some_and(|identity| {
                    identity.root == root && identity.gitignore_generation == gitignore_generation
                })
    }

    pub(super) fn watch_runtime_bytes(&self) -> Option<u64> {
        self.watcher_thread
            .try_lock()?
            .as_ref()
            .map_or(Some(0), WatcherThreadHandle::try_raw_inbox_slot_bytes)
    }

    pub(super) fn try_evict_idle_artifacts_for_root(
        &self,
        deleted_root: Option<&crate::path_identity::ProjectRootId>,
        allow_standing: bool,
    ) -> bool {
        if self
            .try_artifact_eviction_blocker_for_root(true, deleted_root, allow_standing)
            .is_some()
        {
            return false;
        }
        let Some(mut semantic_index) = try_write_unpoisoned(&self.semantic_index) else {
            return false;
        };
        let Some(mut backup) = self.backup.try_lock() else {
            return false;
        };
        let Some(mut embedding_model) = self.semantic_embedding_model.try_lock() else {
            return false;
        };
        let Some(mut refresh_events) = self.semantic_refresh_event_rx.try_lock() else {
            return false;
        };
        let Some(mut refresh_requests) = self.semantic_refresh_tx.try_lock() else {
            return false;
        };
        let Some(mut refresh_worker) = self.semantic_refresh_worker.try_lock() else {
            return false;
        };
        // The checkouts rebuild their in-memory state from disk on the next use.
        let Some(mut data_checkout) = self.data_checkout.try_lock() else {
            return false;
        };
        let Some(mut data_external) = self.data_external.checkouts.try_lock() else {
            return false;
        };
        let Some(mut side_callgraphs) = self.try_idle_side_callgraphs() else {
            return false;
        };
        let Some(data_children) = self.data_children.try_lock_for_idle_release() else {
            return false;
        };
        // Held while a request settles which files it may read, so a refusal
        // here leaves that request's state whole.
        let Some(mut admission) = self.side_callgraphs.try_lock_session_admission() else {
            return false;
        };
        let Some(mut symbol_cache) = try_write_unpoisoned(&self.symbol_cache) else {
            return false;
        };
        if !self.search_exact_memo.try_clear_idle() {
            return false;
        }
        if !allow_standing
            && !self.canonical_cache_root.try_lock().is_some_and(|root| {
                root.as_deref()
                    .is_none_or(crate::semantic_index::try_retire_root_embedding_state)
            })
        {
            return false;
        }
        semantic_index.take();
        backup.release_memory();
        let has_batch = embedding_model.is_some()
            || refresh_events.is_some()
            || refresh_requests.is_some()
            || refresh_worker.is_some()
            || data_checkout.is_some()
            || !data_external.is_empty()
            || !side_callgraphs.is_empty()
            || data_children.has_slots();
        let released = (
            embedding_model.take(),
            refresh_events.take(),
            refresh_requests.take(),
            refresh_worker.take(),
            data_checkout.take(),
            std::mem::take(&mut *data_external),
            // Release the engine without removing the saved side-copy state.
            std::mem::take(&mut *side_callgraphs),
            data_children.take(),
            // Both are rebuilt by the next query that needs them.
            std::mem::take(&mut *admission),
            symbol_cache.take_for_reset(),
        );
        self.semantic_refresh_epoch.fetch_add(1, Ordering::SeqCst);
        self.semantic_refresh_build_epoch.store(0, Ordering::SeqCst);
        self.invalidate_semantic_refresh_probe();
        drop((
            embedding_model,
            refresh_events,
            refresh_requests,
            refresh_worker,
            data_checkout,
            data_external,
            side_callgraphs,
            admission,
            symbol_cache,
        ));
        // Checkout, native session and worker teardown may block the frame loop.
        let queued = aft_index::data_layer::owner_memory::track_detached_drop(
            released
                .4
                .as_ref()
                .map(|checkout| checkout.cached_owner_bytes()),
        );
        let _ = std::thread::Builder::new()
            .name("aft-embedding-release".into())
            .spawn(move || {
                drop(released);
                drop(queued);
                if has_batch {
                    crate::memory::request_checkout_allocator_relief(
                        crate::memory::CheckoutReliefSource::CheckoutTeardown,
                    );
                }
            });
        drop((semantic_index, backup));
        self.inspect_manager.evict_idle_caches();
        self.clear_tsconfig_membership_cache();
        true
    }

    /// Clear the shared symbol cache and return the new active generation.
    pub fn reset_symbol_cache(&self) -> u64 {
        self.symbol_cache
            .write()
            .map(|mut cache| cache.reset())
            .unwrap_or(0)
    }

    /// The watcher sends no rescan request for events lost while a recovery
    /// runs: the project refresh runs again by itself. The index store has to
    /// be told here, or it keeps the state its first comparison found.
    pub(crate) fn record_checkout_pending_watcher_gap(&self) {
        if self.watcher_counters().take_checkout_watcher_gap() {
            self.data_rescan_after_loss();
        }
    }

    #[doc(hidden)]
    pub fn watcher_gap_pending(&self) -> bool {
        self.watcher_gap_epoch() & 1 != 0
    }

    #[doc(hidden)]
    pub fn request_standalone_watcher_reconcile(&self) {
        self.watcher_gap
            .standalone_reconcile
            .store(true, Ordering::Release);
    }

    #[doc(hidden)]
    pub fn standalone_watcher_reconcile_pending(&self) -> bool {
        self.watcher_gap
            .standalone_reconcile
            .load(Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn watcher_gap_epoch(&self) -> u64 {
        self.watcher_gap.epoch.load(Ordering::Acquire)
    }

    #[doc(hidden)]
    pub fn mark_watcher_gap_pending(&self) {
        let mut epoch = self.watcher_gap_epoch();
        loop {
            match self.watcher_gap.epoch.compare_exchange_weak(
                epoch,
                epoch.wrapping_add(2) | 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return,
                Err(current) => epoch = current,
            }
        }
    }

    #[cfg(feature = "test-support")]
    pub(crate) async fn await_watcher_gap_rescan_for_test(&self) {
        while self.watcher_gap_pending() {
            let cleared = self.watcher_gap.cleared.notified();
            tokio::pin!(cleared);
            cleared.as_mut().enable();
            if !self.watcher_gap_pending() {
                return;
            }
            cleared.await;
        }
    }

    /// The watcher is live before taking this snapshot of bound checkouts.
    /// New checkouts bind against disk; current ones must catch up before
    /// their retained text and call-graph views are eligible again.
    #[doc(hidden)]
    pub fn rescan_after_watcher_gap(&self, expected_generation: u64, epoch: u64) {
        self.rescan_after_watcher_gap_from(self.watcher_drain_source(), expected_generation, epoch);
    }

    pub(crate) fn rescan_after_standalone_watcher_attachment(&self, expected_generation: u64) {
        if !self.standalone_watcher_reconcile_pending()
            || !self.take_initial_watcher_attachment(expected_generation)
        {
            return;
        }
        // A checkout bound after this snapshot reads disk with the watcher
        // already live, so it does not need the attachment scan.
        for checkout in self.watcher_gap_checkouts() {
            checkout.rescan_watcher_gap(|_| {});
        }
    }

    /// Has the bound checkouts look, in the background, for changes made
    /// after they were scanned and before the watcher attached.
    pub(crate) fn compare_after_watcher_attachment(&self, expected_generation: u64) {
        if let Some(attached_at) = self.take_watcher_attachment(expected_generation) {
            for checkout in self.watcher_gap_checkouts() {
                checkout.compare_after_watcher_start(attached_at);
            }
        }
    }

    fn rescan_after_watcher_gap_from(
        &self,
        source: WatcherDrainSource,
        expected_generation: u64,
        epoch: u64,
    ) {
        if epoch & 1 == 0
            || self.watcher_gap_epoch() != epoch
            || self.subc_unbound_quiesced()
            || self.configure_generation() != expected_generation
        {
            return;
        }
        let gap = Arc::clone(&self.watcher_gap);
        let generation = Arc::clone(&self.configure_generation);
        let notify_status = self.status_completion_notifier();
        let WatcherDrainSource {
            repair, shutdown, ..
        } = source;
        if shutdown
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Acquire))
            || repair.pending_native_loss().is_some()
        {
            return;
        }
        let clear = move || {
            if generation.load(Ordering::Acquire) == expected_generation
                && !shutdown
                    .as_ref()
                    .is_some_and(|shutdown| shutdown.load(Ordering::Acquire))
                && repair.pending_native_loss().is_none()
                && gap
                    .epoch
                    .compare_exchange(
                        epoch,
                        epoch.wrapping_add(1),
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
            {
                #[cfg(any(test, feature = "test-support"))]
                gap.cleared.notify_waiters();
                notify_status();
            }
        };
        let checkouts = self.watcher_gap_checkouts();
        if checkouts.is_empty() {
            clear();
            return;
        }
        let remaining = Arc::new(AtomicUsize::new(checkouts.len()));
        let clear = Arc::new(clear);
        for checkout in checkouts {
            let remaining = remaining.clone();
            let clear = clear.clone();
            // A failed or refused scan retries without clearing the gap.
            checkout.rescan_watcher_gap(move |scanned| {
                if scanned && remaining.fetch_sub(1, Ordering::AcqRel) == 1 {
                    clear();
                }
            });
        }
    }

    /// Passes the watcher's changed paths to the data layer, if this root
    /// has a bound checkout there, and to its parent folder session, which
    /// finds the repositories added since.
    pub(crate) fn data_note_paths(&self, paths: &[PathBuf]) {
        let checkout = self.data_checkout.lock().clone();
        if let Some(checkout) = checkout {
            checkout.note_paths(paths);
        }
        self.data_children.note_paths(paths);
        if let Some(session) = self.parent_session_at_root() {
            session.note_paths(paths);
        }
    }

    /// An ignore rule outside a checkout cannot be recorded as one of its
    /// paths. As with lost events, queries must disclose the gap while the
    /// checkout finds the files that changed scope without being edited.
    pub(crate) fn data_note_external_ignore_paths(&self, paths: &[PathBuf]) {
        let session = self.config().project_root.clone();
        let checkout = self.data_checkout.lock().clone();
        for checkout in checkout.into_iter().chain(self.data_children.bound()) {
            if paths
                .iter()
                .any(|path| external_rule_applies(path, checkout.root(), session.as_deref()))
            {
                checkout.rescan_after_loss();
            }
        }
    }

    /// Tells the data layer the watcher lost events: as [`Self::data_rescan`],
    /// and queries count as incomplete until that comparison has recorded
    /// what the watcher did not report.
    pub fn data_rescan_after_loss(&self) {
        let checkout = self.data_checkout.lock().clone();
        if let Some(checkout) = checkout {
            checkout.rescan_after_loss();
        }
        self.data_children.rescan_after_loss();
        self.note_lost_parent_events();
    }

    /// Whether an answer from the index may lack changes: some have not reached
    /// the index store yet, or the watcher lost events and the comparison that
    /// finds their changes has not ended. The drain asks for that comparison
    /// before it ends, so the index is looked at last.
    pub fn watcher_query_has_pending_changes(&self) -> bool {
        self.watcher_has_undelivered_changes() || self.index_may_lack_lost_changes()
    }

    /// Whether the index of this root or of a child repository may lack
    /// changes that the watcher lost.
    fn index_may_lack_lost_changes(&self) -> bool {
        // Not one condition: that would hold the first lock for the second.
        let checkout = self.data_checkout.lock().clone();
        checkout.is_some_and(|checkout| checkout.may_lack_lost_changes())
            || self
                .data_children
                .bound()
                .iter()
                .any(|checkout| checkout.may_lack_lost_changes())
    }

    /// Has each bound checkout, this root's and its child repositories',
    /// compare its files with its state again, and a parent folder look for
    /// new repositories, for changes the watcher may not have reported.
    pub fn data_rescan(&self) {
        let checkout = self.data_checkout.lock().clone();
        if let Some(checkout) = checkout {
            checkout.rescan();
        }
        self.data_children.rescan();
        self.note_lost_parent_events();
    }

    /// Has this root's parent folder session, if it has one, look for new
    /// repositories after the watcher lost events.
    pub(crate) fn note_lost_parent_events(&self) {
        if let Some(session) = self.parent_session_at_root() {
            session.note_lost_events();
        }
    }

    fn parent_session_at_root(&self) -> Option<Arc<crate::parent_search::ParentSession>> {
        crate::parent_search::session_at(&self.canonical_cache_root_opt()?)
    }

    pub(super) fn watcher_gap_checkouts(
        &self,
    ) -> Vec<Arc<crate::data_layer::runtime::DataCheckout>> {
        let mut checkouts = self.data_children.bound();
        checkouts.extend(self.data_checkout.lock().as_ref().cloned());
        checkouts
    }

    /// Gate every watcher-maintained artifact after a watcher stops. Files
    /// may change before it starts again, so a later bind must reconcile
    /// from disk instead of serving snapshots that missed those edits.
    pub fn invalidate_artifacts_after_watcher_gap(&self) {
        self.mark_watcher_gap_pending();
        self.next_semantic_persist_epoch();
        self.semantic_index
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        // Enabled semantic indexes must remain reloadable through strict disk
        // verification. A Disabled status would strand them until configure.
        *self
            .semantic_index_status
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = if self.config().indexes.semantic
        {
            SemanticIndexStatus::ready()
        } else {
            SemanticIndexStatus::Disabled
        };
        if let Some(root) = self
            .canonical_cache_root_opt()
            .or_else(|| self.config().project_root.clone())
        {
            crate::cache_freshness::invalidate_verify_memo_strict(&root);
        }
        self.inspect_manager.evict_idle_caches();
        self.reset_symbol_cache();
        self.clear_tsconfig_membership_cache();
    }

    /// Final cleanup for an actor whose project directory no longer exists.
    /// The executor invokes this only after proving the actor has no queued or
    /// running jobs, and always from a detached teardown thread.
    pub(crate) fn teardown_deleted_root(&self) {
        self.inspect_manager.cancel_root_work();
        self.bash_background.detach();
        self.bash_background.clear_db_pool();
        self.backup.lock().clear_db_pool();
        self.shutdown_deleted_root_lsp();
        if let Some(root) = self.applicability_walk_root() {
            drop(self.project_applicability.take_walks(&root));
        }
    }

    /// Takes the language-server applicability walks of an evicted root while a
    /// rebind waits, so a bound root never loses them. Its watcher has stopped,
    /// so they could not be reused anyway. The caller frees them, after the
    /// rebind can go on. `before_taking` runs between the check and the change;
    /// tests use it to rebind there.
    pub(super) fn take_idle_applicability_walks(
        &self,
        before_taking: impl FnOnce(),
    ) -> Option<crate::lsp::ReleasedWalks> {
        let root = self.applicability_walk_root()?;
        self.subc_lifecycle.run_if_unbound(|| {
            before_taking();
            self.project_applicability.take_walks(&root)
        })
    }

    /// The root as the shared walk cache names it. Reads the disk.
    fn applicability_walk_root(&self) -> Option<PathBuf> {
        self.canonical_cache_root_opt()
            .or_else(|| self.config().project_root.clone())
            .map(|root| crate::path_identity::canonicalize_normalized(&root))
    }

    /// Shut down a deleted root's analyzers before reclaiming their on-disk state.
    pub(super) fn shutdown_deleted_root_lsp(&self) {
        let cache_dir = self.cache_dir();
        let mut manager = self.lsp_manager.lock();
        manager.shutdown_all();
        let Some(root) = self
            .canonical_cache_root_opt()
            .or_else(|| self.config().project_root.clone())
        else {
            return;
        };
        // Removal is best effort so a foreign or busy directory cannot extend
        // shutdown after the deleted root's resources have been released.
        let _ = manager.remove_sourcekit_scratch_for_deleted_root(&cache_dir, &root);
    }

    pub fn app(&self) -> Arc<App> {
        Arc::clone(&self.app)
    }

    pub fn is_daemon_mode(&self) -> bool {
        self.app().subc_connection_file().is_some()
    }

    /// Clone the LSP child registry handle. Used by main.rs to give the
    /// signal handler thread a way to SIGKILL LSP children on shutdown.
    pub fn lsp_child_registry(&self) -> crate::lsp::child_registry::LspChildRegistry {
        self.app.lsp_child_registry()
    }

    pub fn stdout_writer(&self) -> SharedStdoutWriter {
        self.app.stdout_writer()
    }
}

#[cfg(test)]
mod sourcekit_scratch_tests {
    use super::*;
    use std::fs;

    #[test]
    fn deleted_root_teardown_removes_only_its_sourcekit_scratch() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("project");
        let other_root = temp.path().join("other-project");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&other_root).unwrap();
        let root = fs::canonicalize(root).unwrap();
        let other_root = fs::canonicalize(other_root).unwrap();
        let cache_parent = temp.path().join("cache");
        fs::create_dir(&cache_parent).unwrap();
        let mut config = Config {
            project_root: Some(root.clone()),
            storage_dir: Some(temp.path().join("storage")),
            cache_dir: Some(cache_parent),
            ..Config::default()
        };
        let warning = crate::root_cache::prepare_cache_root_for_test(&mut config);
        assert!(warning.is_none(), "cache root not enrolled: {warning:?}");
        let ctx = AppContext::new(Box::new(crate::parser::TreeSitterProvider::new()), config);
        ctx.set_canonical_cache_root(root.clone());
        let source = |workspace: &Path| {
            let source = workspace.join("Sources/Example/Example.swift");
            fs::create_dir_all(source.parent().unwrap()).unwrap();
            fs::write(
                workspace.join("Package.swift"),
                "// swift-tools-version: 5.9\n",
            )
            .unwrap();
            fs::write(source.clone(), "struct Example {}\n").unwrap();
            source
        };
        let root_source = source(&root);
        let nested_root = root.join("packages/Example");
        fs::create_dir_all(&nested_root).unwrap();
        let nested_root = fs::canonicalize(nested_root).unwrap();
        let nested_source = source(&nested_root);
        {
            let mut lsp = ctx.lsp();
            lsp.override_binary(
                crate::lsp::registry::ServerKind::SourceKit,
                crate::fake_lsp_test_helper::fake_server_binary(),
            );
            let config = ctx.config();
            for source in [&root_source, &nested_source] {
                let outcomes = crate::lsp::manager::settled_lsp(&mut lsp, |startup_manager| {
                    startup_manager.ensure_server_for_file_detailed(source, &config)
                });
                assert_eq!(outcomes.successful.len(), 1, "outcomes: {outcomes:?}");
            }
        }
        let scratch = |workspace: &Path| {
            let workspace = crate::path_identity::canonicalize_normalized(workspace);
            ctx.cache_dir()
                .join("inspect")
                .join(crate::path_identity::project_scope_key(&workspace))
                .join("sourcekit-lsp")
        };
        let root_scratch = scratch(&root);
        let nested_scratch = scratch(&nested_root);
        let other_scratch = scratch(&other_root);
        let external_scratch = temp.path().join("user-configured-scratch");
        for directory in [
            &root_scratch,
            &nested_scratch,
            &other_scratch,
            &external_scratch,
        ] {
            fs::create_dir_all(directory).unwrap();
            fs::write(directory.join("index.mdb"), "index").unwrap();
        }

        ctx.teardown_deleted_root();
        assert!(root_scratch.is_dir(), "a live checkout keeps its index");
        assert!(
            nested_scratch.is_dir(),
            "a live nested package keeps its index"
        );

        fs::remove_dir_all(&root).unwrap();
        ctx.teardown_deleted_root();
        assert!(!root_scratch.exists(), "a deleted checkout loses its index");
        assert!(
            !nested_scratch.exists(),
            "a deleted checkout loses nested package indexes"
        );
        assert!(
            other_scratch.is_dir(),
            "another checkout's index is untouched"
        );
        assert!(
            external_scratch.is_dir(),
            "cleanup never follows a user-configured external path"
        );
    }
}

/// Whether the changed ignore file `path` can change what the checkout at
/// `root` indexes, without being one of its own files. An ignore file in a
/// folder of the session rules only what lies below that folder, so in a
/// parent folder session it leaves the sibling repositories alone. Git's own
/// exclude files apply wherever they are kept.
fn external_rule_applies(path: &Path, root: &Path, session: Option<&Path>) -> bool {
    if path.starts_with(root) {
        return false;
    }
    let folder_rule = session.is_some_and(|session| path.starts_with(session))
        && crate::watcher_filter::watcher_path_is_ignore_file(path);
    !folder_rule || path.parent().is_some_and(|folder| root.starts_with(folder))
}

#[cfg(test)]
mod external_rule_tests {
    use super::*;

    #[test]
    fn a_folders_ignore_file_leaves_sibling_repositories_alone() {
        let applies = |path: &str| {
            external_rule_applies(
                Path::new(path),
                Path::new("/work/group/app"),
                Some(Path::new("/work")),
            )
        };
        assert!(applies("/work/.ignore"));
        assert!(applies("/work/group/.aftignore"));
        assert!(!applies("/work/group/library/.gitignore"));
        assert!(!applies("/work/group/app/.gitignore"));
        assert!(applies("/work/group/main/.git/info/exclude"));
        assert!(applies("/home/person/dotfiles/.gitignore"));
    }
}

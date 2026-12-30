use super::*;
use crate::access_policy::CallHost;
use crate::lsp::manager::RustAnalyzerSession;
use aft_base::lsp_install_state::{BindTicket, InstallerStateHandle};

impl App {
    pub fn new(provider_factory: LanguageProviderFactory) -> Self {
        Self::new_with_installer(
            provider_factory,
            CallHost::Standalone,
            InstallCoordinator::from_environment,
        )
    }

    /// The services of the daemon's module, where a call without a permission
    /// route is refused instead of allowed.
    pub fn for_daemon() -> Arc<Self> {
        Arc::new(Self::new_with_installer(
            default_language_provider_factory,
            CallHost::Daemon,
            InstallCoordinator::from_environment,
        ))
    }

    /// Index warmup needs the app's storage services, not background language
    /// server maintenance that can outlive the CLI command.
    pub fn for_index_warmup() -> Arc<Self> {
        Arc::new(Self::new_with_installer(
            default_language_provider_factory,
            CallHost::Standalone,
            |_| InstallCoordinator::disabled(),
        ))
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn new_with_lsp_installer_for_test(inputs: crate::LspInstallerInputs) -> io::Result<Self> {
        let coordinator = InstallCoordinator::from_test_inputs(inputs)?;
        Ok(Self::new_with_installer(
            default_language_provider_factory,
            CallHost::Standalone,
            |_| coordinator,
        ))
    }

    fn new_with_installer(
        provider_factory: LanguageProviderFactory,
        call_host: CallHost,
        installer: impl FnOnce(Option<&Path>) -> InstallCoordinator,
    ) -> Self {
        #[cfg(any(test, feature = "test-support"))]
        let test_storage = crate::test_storage::storage_for_context();
        #[cfg(any(test, feature = "test-support"))]
        let test_cache = test_storage.as_ref().map(tempfile::TempDir::path);
        #[cfg(not(any(test, feature = "test-support")))]
        let test_cache = None;
        Self {
            local_secret_masks: Arc::default(),
            db: parking_lot::Mutex::new(None),
            db_path: parking_lot::Mutex::new(None),
            grant_revokes: Arc::default(),
            subc_connection: Default::default(),
            history_roots: Default::default(),
            provider_vault: std::sync::OnceLock::new(),
            route_delivery_sessions: Arc::default(),
            lifecycle_census: crate::lifecycle_census::LifecycleCensusCache::default(),
            active_watchers: AtomicUsize::new(0),
            active_actor_roots: AtomicUsize::new(0),
            open_routes: AtomicUsize::new(0),
            lsp_child_registry: crate::lsp::child_registry::LspChildRegistry::new(),
            lsp_capacity: Arc::default(),
            installer: installer(test_cache),
            stdout_writer: Arc::new(Mutex::new(BufWriter::new(io::stdout()))),
            provider_factory,
            call_host,
            memory_contexts: parking_lot::Mutex::new(BTreeMap::new()),
            project_folder_readers: Default::default(),
            #[cfg(any(test, feature = "test-support"))]
            test_storage,
        }
    }

    pub fn lsp_child_registry(&self) -> crate::lsp::child_registry::LspChildRegistry {
        self.lsp_child_registry.clone()
    }

    pub fn installer_state(&self) -> InstallerStateHandle {
        self.installer.handle()
    }

    pub fn request_lsp_install(&self, root: PathBuf) -> Option<BindTicket> {
        self.installer.bind(root)
    }

    /// Cancel held warnings from an earlier configure for this route, even when
    /// equivalent binds share a configure generation.
    pub fn lsp_install_warning_route(
        &self,
        root: PathBuf,
        session: Option<String>,
    ) -> tokio::sync::watch::Receiver<()> {
        self.installer.warning_route(root, session)
    }

    pub fn cancel_lsp_install_warning_route(&self, root: &Path, session: &Option<String>) {
        self.installer.cancel_warning_route(root, session);
    }

    pub fn observe_lsp_install(
        &self,
        work: impl std::future::Future<Output = ()> + Send + 'static,
    ) {
        self.installer.observe(work);
    }

    pub fn post_lsp_install_settings(&self, sequence: u64, config: &Config) {
        self.installer.settings(sequence, config);
    }

    /// Retire the root's installer requests after its last bound route closes.
    pub fn unbind_lsp_install(&self, root: PathBuf) {
        self.installer.unbind(root);
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.installer.shutdown();
        self.local_secret_masks.clear();
    }
}

impl AppContext {
    #[doc(hidden)]
    pub fn lsp_diagnostics_activity(&self) -> crate::lsp::manager::DiagnosticsActivityGuard {
        crate::lsp::manager::DiagnosticsActivityGuard::begin(&self.lsp_diagnostics_activity)
    }

    /// Start one language server for inspect, holding the LSP manager lock only to
    /// reserve the server and to publish it; the spawn and `initialize`
    /// handshake run unlocked (see
    /// [`crate::lsp::manager::start_applicable_server_unlocked`]).
    pub fn lsp_start_applicable_server_until(
        &self,
        snapshot: &crate::lsp::manager::ApplicableServerSnapshot,
        server: &crate::lsp::roots::ServerKey,
        config: &Config,
        deadline: Instant,
    ) -> crate::lsp::manager::ApplicableServerStartOutcomes {
        crate::lsp::manager::start_applicable_server_unlocked(
            &self.lsp_manager,
            snapshot,
            server,
            config,
            deadline,
        )
    }

    /// Saved Rust checks that still match the inputs as they are now. The
    /// manager lock is released while their fingerprints are checked (see
    /// [`LspManager::saved_rust_checks_unlocked`]).
    pub fn lsp_saved_rust_checks(
        &self,
        deadline: Instant,
    ) -> std::collections::HashMap<
        crate::lsp::roots::ServerKey,
        crate::lsp::completed_rust_check::SavedCheck,
    > {
        LspManager::saved_rust_checks_unlocked(&self.lsp_manager, deadline)
    }

    /// Access the LSP manager.
    pub fn lsp(&self) -> parking_lot::MutexGuard<'_, LspManager> {
        let mut lsp = self.lsp_manager.lock();
        lsp.deliver_pending_watched_backlog();
        lsp
    }

    /// Use worker rust-analyzer policy unless a head has claimed the root.
    pub fn disable_rust_cargo_for_worker(&self) {
        self.note_rust_analyzer_session(RustAnalyzerSession::Worker);
    }

    pub fn note_rust_analyzer_session(&self, session: RustAnalyzerSession) {
        let policy = &self.lsp_rust_worker_policy;
        if session == RustAnalyzerSession::Head {
            policy.claim_head();
        }
        // Inspect must not reuse worker diagnostics after a head claim, even
        // if the background job has not acquired the manager yet.
        if !policy.is_claimed() || policy.head_promotion_pending() {
            let mut manager = self.lsp_manager.lock();
            if session == RustAnalyzerSession::Worker {
                manager.note_rust_analyzer_session(session);
            }
            manager.finish_rust_analyzer_promotion();
        }
    }

    /// Record the caller's policy at admission without waiting for a worker
    /// analyzer to be replaced.
    pub fn note_rust_analyzer_session_on_request_loop(&self, session: RustAnalyzerSession) {
        let policy = &self.lsp_rust_worker_policy;
        match session {
            RustAnalyzerSession::Head if policy.claim_head() => {
                let manager = Arc::clone(&self.lsp_manager);
                if let Err(error) = std::thread::Builder::new()
                    .name("aft-lsp-head-policy".into())
                    .spawn(move || manager.lock().finish_rust_analyzer_promotion())
                {
                    crate::slog_error!("could not queue rust-analyzer head promotion: {error}");
                }
            }
            RustAnalyzerSession::Worker if !policy.is_claimed() => {
                self.lsp_manager.lock().note_rust_analyzer_session(session);
            }
            _ => {}
        }
    }

    /// The LSP manager if no other thread holds it right now. For callers on
    /// the daemon's request loop, which must not wait behind a server start or a
    /// diagnostics request.
    pub fn try_lsp(&self) -> Option<parking_lot::MutexGuard<'_, LspManager>> {
        let mut lsp = self.lsp_manager.try_lock()?;
        lsp.deliver_pending_watched_backlog();
        Some(lsp)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp_install::write_cache_fixture;
    use aft_lsp_install::{
        cache_paths::CachePaths, digest::DigestCache, lock::InstallLock, validate::NpmMetadata,
    };

    fn seed_npm(cache: &CachePaths, package: &str, executable: &str, version: &str) -> PathBuf {
        let folder = cache.npm_bin(package);
        std::fs::create_dir_all(&folder).unwrap();
        let binary = folder.join(format!("{executable}{}", std::env::consts::EXE_SUFFIX));
        write_cache_fixture(&binary, b"#!/bin/sh\nexit 0\n").unwrap();
        NpmMetadata {
            version: version.into(),
            installed_at: String::new(),
            sha256: Some(DigestCache::default().sha256(&binary).unwrap()),
        }
        .write(&cache.package(package))
        .unwrap();
        folder
    }

    fn validation_app(cache: &Path) -> Arc<App> {
        Arc::new(App::new_with_installer(
            default_language_provider_factory,
            CallHost::Standalone,
            |_| InstallCoordinator::validation_only(cache.to_owned()),
        ))
    }

    fn probe_app(app: &App, root: &Path) -> Arc<aft_base::lsp_install_state::InstallerSnapshot> {
        let handle = app.installer_state();
        let ticket = app.request_lsp_install(root.to_owned()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        handle.wait_settled(&ticket, || Instant::now() < deadline);
        assert!(Instant::now() < deadline, "installer ticket did not settle");
        handle.snapshot()
    }

    #[test]
    fn lsp_install_publication_refreshes_project_status_without_config_publication() {
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let unrelated_cache = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(project.path());
        let source = root.join("sample.appinstall");
        std::fs::write(&source, "sample\n").unwrap();
        let marker = "app-install-root.json";
        std::fs::write(root.join(marker), "{}\n").unwrap();
        let binary = "aft-test-app-install-lsp";
        let app = validation_app(cache.path());
        let independent = validation_app(unrelated_cache.path());
        let ctx = Arc::new(AppContext::from_app(
            Arc::clone(&app),
            Config {
                project_root: Some(root.clone()),
                lsp_servers: vec![crate::config::UserServerDef {
                    id: "app-install-test".into(),
                    binary: binary.into(),
                    extensions: vec!["appinstall".into()],
                    args: Vec::new(),
                    root_markers: vec![marker.into()],
                    env: Default::default(),
                    initialization_options: None,
                    disabled: false,
                }],
                ..Config::default()
            },
        ));
        ctx.bind_status_context();
        ctx.set_config((*ctx.config()).clone());
        assert!(ctx.wait_for_project_applicability(Duration::from_secs(5)));
        let missing = ctx.status_bar_count_values();
        assert_eq!(missing.diagnostics, Some("producer_missing"));
        assert_eq!(missing.diagnostics_gaps.len(), 1);
        assert_eq!(missing.diagnostics_gaps[0]["producer"], binary);
        let config = ctx.config();
        assert!(!ctx
            .lsp()
            .navigation_requires_deferred_execution(&source, &config));

        let paths = CachePaths::new(cache.path());
        let folder = seed_npm(&paths, "pyright", "pyright-langserver", "1.2.3");
        write_cache_fixture(
            &folder.join(format!("{binary}{}", std::env::consts::EXE_SUFFIX)),
            b"#!/bin/sh\nexit 0\n",
        )
        .unwrap();
        let lsp = ctx.lsp();
        let first = probe_app(&app, &root);
        drop(lsp);
        assert_eq!(first.folders, [folder.clone()]);
        assert!(probe_app(&independent, &root).folders.is_empty());
        assert!(ctx
            .lsp()
            .navigation_requires_deferred_execution(&source, &config));
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let status = ctx.status_bar_count_values();
            if status.diagnostics != Some("producer_missing") || Instant::now() >= deadline {
                assert_eq!(status.diagnostics, Some("pending"));
                assert!(status.diagnostics_gaps.is_empty());
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let executable = folder.join(format!(
            "pyright-langserver{}",
            std::env::consts::EXE_SUFFIX
        ));
        std::fs::write(&executable, b"#!/bin/sh\nexit 1\n").unwrap();
        let mut metadata = NpmMetadata::read(&paths.package("pyright")).unwrap();
        metadata.sha256 = Some(DigestCache::default().sha256(&executable).unwrap());
        metadata.write(&paths.package("pyright")).unwrap();
        let replaced = probe_app(&app, &root);
        assert_eq!(replaced.folders, first.folders);
        assert_eq!(replaced.folders_epoch, first.folders_epoch + 1);
        assert_eq!(probe_app(&independent, &root).folders_epoch, 0);
        assert!(Arc::ptr_eq(&config, &ctx.config()));
    }

    #[test]
    fn lsp_install_observer_stops_when_its_context_is_dropped() {
        let cache = tempfile::tempdir().unwrap();
        let app = validation_app(cache.path());
        let ctx = AppContext::from_app(Arc::clone(&app), Config::default());
        let stopped = ctx
            .installer_applicability_observer
            .as_ref()
            .unwrap()
            .stopped
            .clone();
        assert_eq!(
            stopped.try_recv(),
            Err(crossbeam_channel::TryRecvError::Empty)
        );

        drop(ctx);
        assert_eq!(
            stopped.recv_timeout(Duration::from_secs(30)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected),
            "the observer must exit while the App is still alive"
        );
        assert!(probe_app(&app, cache.path()).folders.is_empty());
    }

    #[test]
    fn app_installer_stale_prepared_bind_cannot_restore_removed_sdk_pin() {
        use crate::subc_config::PreparedBindConfig;

        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join("sample.ts"), "export {};\n").unwrap();
        let cache_paths = CachePaths::new(cache.path());
        let sdk = seed_npm(&cache_paths, "typescript", "tsserver", "7.0.0");
        let server = seed_npm(
            &cache_paths,
            "typescript-language-server",
            "typescript-language-server",
            "5.0.0",
        );
        let user = cache.path().join("config.json");
        std::fs::write(&user, r#"{"lsp":{"versions":{"typescript":"7.0.0"}}}"#).unwrap();
        let prepared = PreparedBindConfig::read(
            Some(&user),
            project.path(),
            &crate::harness::Harness::Opencode,
        )
        .unwrap();
        let app = validation_app(cache.path());
        let connected = Config {
            project_root: Some(project.path().to_owned()),
            harness: Some(crate::harness::Harness::Opencode),
            ..prepared.resolved().clone()
        };
        let mut settings = prepared.sources(&connected);
        settings.owns_user_watch = false;
        let ctx = AppContext::from_app(Arc::clone(&app), connected);
        crate::config_live::stage_configure_sources(settings);
        crate::config_live::finish_configure(&ctx, true);
        app.post_lsp_install_settings(prepared.installer_read_sequence(), prepared.resolved());
        let pinned = probe_app(&app, project.path());
        assert_eq!(pinned.folders, [sdk, server.clone()]);
        assert!(pinned.auto_install_binaries.contains("tsserver"));
        assert!(!cache.path().join("last-lsp-autoinstall.json").exists());

        let lock = InstallLock::try_acquire(&cache_paths, "typescript", SystemTime::now().into())
            .unwrap()
            .unwrap();
        let busy = probe_app(&app, project.path());
        assert_eq!(
            busy.folders, pinned.folders,
            "a compatible folder survives a peer's lock"
        );
        assert_eq!(busy.folders_epoch, pinned.folders_epoch);
        assert!(busy.inflight_by_root[project.path()].contains("tsserver"));

        std::fs::write(&user, "{}").unwrap();
        crate::config_live::reload_config_now(&ctx);
        let unpinned = probe_app(&app, project.path());
        assert_eq!(unpinned.folders, [server]);
        assert!(unpinned.folders_epoch > pinned.folders_epoch);

        drop(lock);
        app.post_lsp_install_settings(prepared.installer_read_sequence(), prepared.resolved());
        let after_stale_bind = probe_app(&app, project.path());
        assert_eq!(after_stale_bind.folders, unpinned.folders);
        assert_eq!(after_stale_bind.folders_epoch, unpinned.folders_epoch);
    }
}

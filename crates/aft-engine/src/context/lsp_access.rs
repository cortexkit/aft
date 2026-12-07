use super::*;
use aft_base::lsp_install_state::{BindTicket, InstallerStateHandle};

impl App {
    pub fn lsp_child_registry(&self) -> crate::lsp::child_registry::LspChildRegistry {
        self.lsp_child_registry.clone()
    }

    pub fn installer_state(&self) -> InstallerStateHandle {
        self.installer.handle()
    }

    pub fn request_lsp_install(&self, root: PathBuf) -> Option<BindTicket> {
        // No coordinator runs yet, so the request settles immediately and the published state stays empty.
        // This releases the warning worker without waiting for cache validation.
        let ticket = self.installer.bind(root)?;
        self.installer.settle(&ticket);
        Some(ticket)
    }
}

impl Drop for App {
    fn drop(&mut self) {
        self.installer.shutdown();
    }
}

impl AppContext {
    #[doc(hidden)]
    pub fn lsp_diagnostics_activity(&self) -> impl Drop {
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

    #[doc(hidden)]
    pub fn current_lsp_observations(
        &self,
        mut snapshots: Vec<crate::alert_state::AcceptedDiagnosticSnapshot>,
    ) -> Vec<crate::alert_state::AcceptedDiagnosticSnapshot> {
        self.lsp()
            .retain_current_watched_observations(&mut snapshots);
        snapshots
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

    /// Keep Cargo-driven rust-analyzer checks off for this root from the first
    /// worker call on (see [`LspManager::disable_rust_cargo_for_worker`]).
    ///
    /// Every worker tool call asks for this, so the flag is read without the
    /// manager lock first: once it is set the call returns at once instead of
    /// waiting behind a language-server start or a diagnostics request that
    /// holds the lock. After one call sets the flag, later calls never take
    /// the lock; only calls racing that first one may still contend for it.
    pub fn disable_rust_cargo_for_worker(&self) {
        if self
            .lsp_rust_worker_policy
            .load(std::sync::atomic::Ordering::Acquire)
        {
            return;
        }
        self.lsp_manager.lock().disable_rust_cargo_for_worker();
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

    #[test]
    fn app_installer_publication_reaches_existing_manager_without_config_publication() {
        let project = tempfile::tempdir().unwrap();
        let cache = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(project.path());
        let source = root.join("sample.appinstall");
        std::fs::write(&source, "sample\n").unwrap();
        let marker = "app-install-root.json";
        std::fs::write(root.join(marker), "{}\n").unwrap();
        let binary = "aft-test-app-install-lsp";
        crate::executable_cache::write_executable(
            &cache.path().join(binary),
            b"#!/bin/sh\nexit 0\n",
        )
        .unwrap();
        let app = App::default_shared();
        let ctx = AppContext::from_app(
            Arc::clone(&app),
            Config {
                project_root: Some(root),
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
        );
        let config = ctx.config();
        assert!(!ctx
            .lsp()
            .navigation_requires_deferred_execution(&source, &config));

        let mut draft = app.installer.draft();
        draft.snapshot.folders.push(cache.path().to_path_buf());
        assert!(app.installer.publish(draft));
        assert!(ctx
            .lsp()
            .navigation_requires_deferred_execution(&source, &config));
        assert!(Arc::ptr_eq(&config, &ctx.config()));
    }
}

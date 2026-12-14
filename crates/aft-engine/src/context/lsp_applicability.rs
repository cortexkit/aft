use super::*;

pub(super) struct ProjectApplicability {
    pub(super) progress: Arc<ProjectApplicabilityProgress>,
    manager: Arc<parking_lot::Mutex<LspManager>>,
    status_context: Arc<Mutex<Weak<AppContext>>>,
}

pub(super) struct InstallerObserver {
    /// Dropping the sender also wakes an observer that is waiting for a publication.
    _stop: tokio::sync::oneshot::Sender<()>,
    #[cfg(test)]
    pub(super) stopped: crossbeam_channel::Receiver<()>,
}

impl ProjectApplicability {
    pub(super) fn new(
        manager: Arc<parking_lot::Mutex<LspManager>>,
        status_context: Arc<Mutex<Weak<AppContext>>>,
    ) -> Self {
        Self {
            progress: Arc::default(),
            manager,
            status_context,
        }
    }

    pub(super) fn observe_installer(
        self: &Arc<Self>,
        app: &App,
        config: &Arc<RwLock<Arc<Config>>>,
    ) -> InstallerObserver {
        let installer = app.installer_state();
        let mut publications = installer.subscribe();
        let mut epoch = installer.snapshot().folders_epoch;
        let applicability = Arc::downgrade(self);
        let config = Arc::downgrade(config);
        let (stop, mut cancelled) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let (completion, stopped) = crossbeam_channel::bounded(0);
        app.observe_lsp_install(async move {
            #[cfg(test)]
            let _completion = completion;
            loop {
                tokio::select! {
                    biased;
                    _ = &mut cancelled => break,
                    changed = publications.changed() => if changed.is_err() { break },
                }
                let next_epoch = installer.snapshot().folders_epoch;
                if next_epoch == epoch {
                    continue;
                }
                epoch = next_epoch;
                let (Some(applicability), Some(config)) =
                    (applicability.upgrade(), config.upgrade())
                else {
                    break;
                };
                // Keep the read lock through enqueueing so an older root cannot
                // replace the pending refresh for a concurrently published root.
                let config = config
                    .read()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if config.project_root.is_some() {
                    applicability.refresh(Arc::clone(&config), false);
                }
            }
        });
        InstallerObserver {
            _stop: stop,
            #[cfg(test)]
            stopped,
        }
    }

    /// Refreshes the project snapshot on one worker. Batches arriving during a
    /// walk replace one pending request instead of creating waiting threads.
    pub(super) fn refresh(&self, config: Arc<Config>, root_changed: bool) {
        // Applicability only reads project files and LSP settings. A detached
        // walk must not keep storage locks and pinned directories alive after
        // the context's last storage-using owner has gone away.
        let mut walk_config = (*config).clone();
        walk_config.cache_lease = None;
        walk_config.storage_lease = None;
        let config = Arc::new(walk_config);
        let progress = Arc::clone(&self.progress);
        let mut refresh = progress.refresh.lock();
        let epoch = progress
            .requested
            .fetch_add(1, Ordering::SeqCst)
            .wrapping_add(1);
        let root_changed = root_changed
            || refresh
                .pending
                .as_ref()
                .is_some_and(|request| request.root_changed);
        refresh.pending = Some(ApplicabilityRefresh {
            config,
            epoch,
            root_changed,
        });
        if refresh.running {
            return;
        }
        if refresh
            .pending
            .as_ref()
            .is_some_and(|request| request.config.project_root.is_none())
        {
            refresh.pending = None;
            drop(refresh);
            progress.settle(epoch);
            return;
        }
        refresh.running = true;
        drop(refresh);
        let manager = Arc::clone(&self.manager);
        let status_context = Arc::clone(&self.status_context);
        #[cfg(test)]
        progress.refresh_spawns.fetch_add(1, Ordering::SeqCst);
        let worker_progress = Arc::clone(&progress);
        let spawned = std::thread::Builder::new()
            .name("aft-lsp-applicability".to_string())
            .spawn(move || {
                // A panic must release the worker reservation as well as waiters.
                struct WorkerGuard(Arc<ProjectApplicabilityProgress>, bool);
                impl Drop for WorkerGuard {
                    fn drop(&mut self) {
                        if self.1 {
                            let pending = {
                                let mut refresh = self.0.refresh.lock();
                                refresh.running = false;
                                refresh.pending.take()
                            };
                            if let Some(request) = pending {
                                self.0.settle(request.epoch);
                            }
                        }
                    }
                }
                struct Settled(Arc<ProjectApplicabilityProgress>, u64);
                impl Drop for Settled {
                    fn drop(&mut self) {
                        self.0.settle(self.1);
                    }
                }
                let progress = worker_progress;
                let mut worker = WorkerGuard(Arc::clone(&progress), true);
                loop {
                    let request = {
                        let mut refresh = progress.refresh.lock();
                        match refresh.pending.take() {
                            Some(request) => request,
                            None => {
                                refresh.running = false;
                                worker.1 = false;
                                break;
                            }
                        }
                    };
                    let ApplicabilityRefresh {
                        config,
                        epoch,
                        root_changed,
                    } = request;
                    let settled = Settled(Arc::clone(&progress), epoch);
                    // Even a superseded root change must clear the previous root's
                    // snapshot: a later watcher-only request may now own publication.
                    if root_changed {
                        manager.lock().clear_project_applicability();
                    }
                    let Some(root) = config.project_root.as_deref() else {
                        continue;
                    };
                    let current = || progress.requested.load(Ordering::SeqCst) == epoch;
                    progress.pause_while_held();
                    if !current() {
                        continue;
                    }
                    #[cfg(test)]
                    progress.note_scan_for_test();
                    let walk = match crate::lsp::manager::walk_applicable_area(
                        root, None, &config, None,
                    ) {
                        Ok(walk) => walk,
                        Err(error) => {
                            // Entry-limit failures are logged by the cache once
                            // per retry, not on every lookup during backoff.
                            if !matches!(
                                error,
                                crate::lsp::manager::ApplicabilityResolutionError::EntryLimitReached { .. }
                            ) {
                                crate::slog_warn!(
                                    "language-server applicability walk stopped early: {error:?}"
                                );
                            }
                            if current() {
                                let mut lsp = manager.lock();
                                if current() {
                                    lsp.clear_project_applicability();
                                }
                            }
                            continue;
                        }
                    };
                    {
                        let mut lsp = manager.lock();
                        if !current() {
                            continue;
                        }
                        let snapshot = lsp.classify_applicable_servers(walk, &config);
                        lsp.store_project_applicability(snapshot);
                    }
                    // Waiters need the stored result, not status publication.
                    drop(settled);
                    let ctx = status_context
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .upgrade();
                    if let Some(ctx) = ctx {
                        ctx.signal_status_changed();
                    }
                }
            });
        if let Err(error) = spawned {
            let pending = {
                let mut refresh = progress.refresh.lock();
                refresh.running = false;
                refresh.pending.take()
            };
            if let Some(request) = pending {
                progress.settle(request.epoch);
            }
            crate::slog_warn!("could not start the language-server applicability walk: {error}");
        }
    }
}

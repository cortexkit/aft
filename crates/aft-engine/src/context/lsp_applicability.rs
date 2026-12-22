use super::*;

pub(super) struct ProjectApplicability {
    pub(super) progress: Arc<ProjectApplicabilityProgress>,
    manager: Arc<parking_lot::Mutex<LspManager>>,
    status_context: Arc<Mutex<Weak<AppContext>>>,
    /// The project folder was evicted and has not been configured since, so
    /// a walk that ends now leaves nothing in the shared cache.
    evicted: Arc<AtomicBool>,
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
            evicted: Arc::default(),
        }
    }

    /// Give back the evicted folder's walks. The manager keeps which servers
    /// applied, so a returning folder reports as before until its next walk.
    pub(super) fn release_walks(&self, root: &Path) {
        // Marked first: a walk that is still running keeps its cache entry
        // here, and releases it itself when it ends.
        self.evicted.store(true, Ordering::SeqCst);
        crate::lsp::release_applicability_walks(root);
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
                    applicability.enqueue(Arc::clone(&config), false);
                }
            }
        });
        InstallerObserver {
            _stop: stop,
            #[cfg(test)]
            stopped,
        }
    }

    /// Refreshes the snapshot of a folder in use.
    pub(super) fn refresh(&self, config: Arc<Config>, root_changed: bool) {
        self.evicted.store(false, Ordering::SeqCst);
        self.enqueue(config, root_changed);
    }

    /// Refreshes the project snapshot on one worker. Batches arriving during a
    /// walk replace one pending request instead of creating waiting threads.
    fn enqueue(&self, config: Arc<Config>, root_changed: bool) {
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
        let evicted = Arc::clone(&self.evicted);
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
                    let walk =
                        crate::lsp::manager::walk_applicable_area(root, None, &config, None);
                    if evicted.load(Ordering::SeqCst) {
                        crate::lsp::release_applicability_walks(root);
                    }
                    let walk = match walk {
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

#[cfg(test)]
mod eviction_tests {
    use super::*;

    const FOLDERS: usize = 4;

    fn folder(name: &str) -> (tempfile::TempDir, PathBuf, Arc<AppContext>) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap().join(name);
        std::fs::create_dir(&root).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        for file in 0..50 {
            std::fs::write(root.join(format!("file_{file}.rs")), "fn f() {}\n").unwrap();
        }
        let config = Config {
            project_root: Some(root.clone()),
            ..Config::default()
        };
        let ctx = Arc::new(AppContext::new(
            Box::new(crate::parser::TreeSitterProvider::new()),
            config.clone(),
        ));
        ctx.set_config(config);
        settle(&ctx);
        (temp, root, ctx)
    }

    fn settle(ctx: &AppContext) {
        assert!(ctx.wait_for_project_applicability(Duration::from_secs(30)));
    }

    fn evict(ctx: &Arc<AppContext>) {
        ctx.mark_subc_unbound();
        assert!(ctx.try_evict_idle_artifacts());
        ctx.release_idle_reopenable_resources_in_background()
            .join()
            .unwrap();
    }

    fn servers(root: &Path, ctx: &AppContext) -> Vec<crate::lsp::roots::ServerKey> {
        let walk =
            crate::lsp::manager::walk_applicable_area(root, None, &ctx.config(), None).unwrap();
        ctx.lsp()
            .classify_applicable_servers(walk, &ctx.config())
            .server_keys
    }

    #[test]
    fn evicted_folders_hold_no_applicability_walks_and_find_the_same_servers_again() {
        let folders = (0..FOLDERS)
            .map(|index| folder(&format!("folder-{index}")))
            .collect::<Vec<_>>();
        let held = |root: &Path| crate::lsp::retained_applicability_bytes(root);
        let before = folders
            .iter()
            .map(|(_, root, ctx)| {
                assert!(held(root) > 0, "no walk is cached for {}", root.display());
                servers(root, ctx)
            })
            .collect::<Vec<_>>();
        assert!(!before[0].is_empty());

        let (evicted, kept) = folders.split_at(FOLDERS - 1);
        for (_, root, ctx) in evicted {
            evict(ctx);
            assert_eq!(held(root), 0, "{}", root.display());
            assert!(
                ctx.lsp().has_project_applicability(),
                "the recorded servers must survive for the folder's return"
            );
        }
        assert!(held(&kept[0].1) > 0, "a folder in use lost its walk");

        for ((_, root, ctx), before) in folders.iter().zip(&before) {
            ctx.mark_subc_bound();
            ctx.set_config((*ctx.config()).clone());
            settle(ctx);
            assert_eq!(&servers(root, ctx), before);
            assert!(held(root) > 0, "a returning folder caches its walk again");
        }
    }

    /// A walk asked for before the eviction can end after it.
    #[test]
    fn a_walk_that_outlives_its_folder_releases_its_result() {
        let (_temp, root, ctx) = folder("late");
        let walks = ctx.hold_project_applicability_walks_for_test();
        ctx.refresh_project_applicability(ctx.config(), false);
        evict(&ctx);
        drop(walks);
        settle(&ctx);
        assert_eq!(crate::lsp::retained_applicability_bytes(&root), 0);
    }
}

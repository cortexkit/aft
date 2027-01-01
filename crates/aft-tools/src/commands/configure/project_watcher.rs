//! Starts, installs and restores the file watcher of a project.

use super::*;

static WATCHER_GENERATION: AtomicU64 = AtomicU64::new(0);

#[cfg(test)]
pub(super) fn start_project_watcher_with<W, E, F>(
    ctx: &AppContext,
    root_path: &Path,
    extra_watch_paths: Vec<PathBuf>,
    attach: F,
) where
    W: Send + 'static,
    E: std::fmt::Display + Send + 'static,
    F: FnOnce(PathBuf, Vec<PathBuf>, crate::watcher_filter::RawEventSender) -> Result<W, E>
        + Send
        + 'static,
{
    start_project_watcher_with_spawn(ctx, root_path, extra_watch_paths, attach, |builder, job| {
        builder.spawn(job)
    });
}

#[cfg(test)]
pub(super) fn start_project_watcher_with_spawn<W, E, F, S>(
    ctx: &AppContext,
    root_path: &Path,
    extra_watch_paths: Vec<PathBuf>,
    attach: F,
    spawn: S,
) where
    W: Send + 'static,
    E: std::fmt::Display + Send + 'static,
    F: FnOnce(PathBuf, Vec<PathBuf>, crate::watcher_filter::RawEventSender) -> Result<W, E>
        + Send
        + 'static,
    S: FnOnce(thread::Builder, Box<dyn FnOnce() + Send>) -> std::io::Result<thread::JoinHandle<()>>,
{
    if let Some(prepared) =
        prepare_project_watcher_runtime(ctx, root_path, extra_watch_paths, attach, spawn, false)
    {
        prepared.publish(ctx, None, false);
    }
}

pub(super) struct PreparedWatcher {
    pub(super) dispatch: crossbeam_channel::Receiver<watcher_filter::WatcherDispatchEvent>,
    pub(super) runtime: WatcherThreadHandle,
    pub(super) thread_id: thread::ThreadId,
    pub(super) sees_config: Option<bool>,
    pub(super) attached: Arc<AtomicBool>,
    pub(super) attached_at: Arc<OnceLock<Instant>>,
    pub(super) start: crate::context::ProjectWatcherStart,
}

#[cfg(test)]
#[test]
fn watcher_preparation_does_not_hold_admission_or_publish_into_a_closed_generation() {
    let root = tempfile::tempdir().unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            project_root: Some(root.path().to_path_buf()),
            storage_dir: Some(root.path().join("state")),
            ..Config::default()
        },
    );
    ctx.set_canonical_cache_root(root.path().to_path_buf());
    ctx.mark_subc_bound();
    let generation = ctx.configure_generation();
    std::thread::scope(|scope| {
        let (entered, wait) = mpsc::channel();
        let (ready, release) = mpsc::channel();
        let ctx = &ctx;
        let path = root.path();
        let restore = scope.spawn(move || {
            let prepared = prepare_project_watcher_runtime(
                ctx,
                path,
                Vec::new(),
                move |_, _, tx| {
                    entered.send(()).unwrap();
                    release.recv().unwrap();
                    Ok::<_, &'static str>(tx)
                },
                |builder, job| builder.spawn(job),
                true,
            )
            .unwrap();
            prepared.publish_if_current(ctx, generation, 0, true)
        });
        wait.recv_timeout(Duration::from_secs(30)).unwrap();
        ctx.mark_subc_unbound();
        ready.send(()).unwrap();
        assert_eq!(restore.join().unwrap(), None);
        assert!(!ctx.watcher_runtime_active());
    });
}

impl PreparedWatcher {
    pub(super) fn publish(
        self,
        ctx: &AppContext,
        expected_gap_epoch: Option<u64>,
        reconcile_on_attach: bool,
    ) -> bool {
        self.start.installing();
        if !ctx.install_watcher_runtime_with_thread_id(
            self.dispatch,
            self.runtime,
            self.thread_id,
            expected_gap_epoch,
            reconcile_on_attach.then_some(self.attached),
        ) {
            return false;
        }
        self.start.installed();
        if let Some(sees_config) = self.sees_config {
            ctx.config_live()
                .set_project_watcher_sees_config(sees_config);
        }
        true
    }

    pub(super) fn publish_if_current(
        self,
        ctx: &AppContext,
        generation: u64,
        gap_epoch: u64,
        replace: bool,
    ) -> Option<bool> {
        self.publish_if_current_with(ctx, generation, gap_epoch, replace, || {})
    }

    pub(super) fn publish_if_current_with(
        self,
        ctx: &AppContext,
        generation: u64,
        gap_epoch: u64,
        replace: bool,
        before_install: impl FnOnce(),
    ) -> Option<bool> {
        ctx.run_if_subc_bound_generation(generation, || {
            if ctx.watcher_gap_epoch() != gap_epoch || (!replace && ctx.watcher_runtime_active()) {
                return false;
            }
            before_install();
            self.publish(ctx, Some(gap_epoch), false)
        })
    }
}

#[cfg(test)]
#[test]
fn watcher_review3_gap_change_before_install_refuses_publication() {
    let root = tempfile::tempdir().unwrap();
    let ctx = crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        Config {
            project_root: Some(root.path().to_path_buf()),
            ..Config::default()
        },
    );
    ctx.set_canonical_cache_root(root.path().to_path_buf());
    ctx.mark_subc_bound();
    let generation = ctx.configure_generation();
    let epoch = ctx.watcher_gap_epoch();
    let prepare = || {
        prepare_project_watcher_runtime(
            &ctx,
            root.path(),
            Vec::new(),
            |_, _, tx| Ok::<_, &'static str>(tx),
            |builder, job| builder.spawn(job),
            true,
        )
        .unwrap()
    };
    let initial = prepare();
    let initial_id = initial.thread_id;
    assert_eq!(
        initial.publish_if_current(&ctx, generation, epoch, true),
        Some(true)
    );
    let published = prepare().publish_if_current_with(&ctx, generation, epoch, true, || {
        ctx.mark_watcher_gap_pending();
    });
    assert_eq!(
        published,
        Some(false),
        "a replacement published against a superseded gap epoch"
    );
    assert_eq!(ctx.watcher_runtime_thread_id_for_test(), Some(initial_id));
    assert!(ctx.watcher_gap_pending());
}

pub(super) fn prepare_project_watcher_runtime<W, E, F, S>(
    ctx: &AppContext,
    root_path: &Path,
    extra_watch_paths: Vec<PathBuf>,
    attach: F,
    spawn: S,
    await_backend: bool,
) -> Option<PreparedWatcher>
where
    W: Send + 'static,
    E: std::fmt::Display + Send + 'static,
    F: FnOnce(PathBuf, Vec<PathBuf>, crate::watcher_filter::RawEventSender) -> Result<W, E>
        + Send
        + 'static,
    S: FnOnce(thread::Builder, Box<dyn FnOnce() + Send>) -> std::io::Result<thread::JoinHandle<()>>,
{
    let generation = WATCHER_GENERATION
        .fetch_add(1, Ordering::SeqCst)
        .wrapping_add(1);
    let (dispatch_tx, dispatch_rx) = watcher_filter::watcher_dispatch_channel();
    let shutdown = Arc::new(AtomicBool::new(false));
    let thread_shutdown = Arc::clone(&shutdown);
    let attached = Arc::new(AtomicBool::new(false));
    let thread_attached = Arc::clone(&attached);
    let attached_at = Arc::new(OnceLock::new());
    let thread_attached_at = Arc::clone(&attached_at);
    let start = ctx.project_watcher_start(root_path);
    let thread_start = start.clone();

    let root_path = root_path.to_path_buf();
    let watcher_counters = crate::context::watcher_counters_for_root(&root_path);
    let db = ctx.database_for_background_observation();
    watcher_filter::load_watcher_observations(&root_path, &watcher_counters, db.as_ref());
    let watched_root = root_path.clone();
    let check_config_on_attach = ctx.config_live().project_config_attach_check();
    let filter_config = WatcherFilterConfig::new(root_path.clone(), ctx.git_common_dir())
        .with_config_reload_signal(ctx.config_live().signal())
        .with_root_checked_by_daemon(ctx.is_daemon_mode());
    let shared_gitignore = ctx.shared_gitignore();
    let gitignore_generation = ctx.gitignore_generation();
    let session_for_bg = log_ctx::current_context();
    let sync_start = await_backend || file_watcher_sync_start_for_test();
    let (start_tx, start_rx) = mpsc::channel::<Result<(), String>>();
    let start_tx = sync_start.then_some(start_tx);
    #[cfg(target_os = "linux")]
    let shared_filter = Arc::new(watcher_filter::SharedFilterWorker::default());
    #[cfg(target_os = "linux")]
    let attachment_filter = Arc::clone(&shared_filter);
    let thread_name = if cfg!(target_os = "linux") {
        "aft-watcher-attach"
    } else {
        "aft-watcher-filter"
    };

    let join = spawn(
        thread::Builder::new().name(thread_name.to_string()),
        Box::new(move || {
            log_ctx::with_context(session_for_bg, || {
                let attach_with_start =
                    move |root: PathBuf,
                          extra_watch_paths: Vec<PathBuf>,
                          tx: crate::watcher_filter::RawEventSender| {
                        // The watcher thread holds both until the watch ends.
                        // The session hears of the attachment first, so a
                        // watched folder never misses that walk.
                        let result = attach(root, extra_watch_paths, tx).map(|watcher| {
                            crate::parent_search::watcher_attached(&watched_root);
                            let live =
                                crate::watcher_backend::counters::LiveWatch::new(watcher_counters);
                            (live, watcher)
                        });
                        if result.is_ok() {
                            let _ = thread_attached_at.set(Instant::now());
                            thread_attached.store(true, Ordering::Release);
                            thread_start.attached();
                        } else {
                            thread_start.failed();
                        }
                        if let Some(start_tx) = start_tx {
                            let _ = start_tx.send(
                                result
                                    .as_ref()
                                    .map(|_| ())
                                    .map_err(|error| format!("watcher init failed: {error}")),
                            );
                        }
                        if result.is_ok() {
                            // The backend cannot report edits made before its
                            // shared config directory watch attached.
                            if let Some(check) = check_config_on_attach {
                                check();
                            }
                        }
                        result
                    };
                #[cfg(not(target_os = "linux"))]
                watcher_filter::run_watcher_thread(
                    filter_config,
                    extra_watch_paths,
                    shared_gitignore,
                    gitignore_generation,
                    dispatch_tx,
                    thread_shutdown,
                    attach_with_start,
                );
                #[cfg(target_os = "linux")]
                watcher_filter::run_shared_watcher(
                    filter_config,
                    extra_watch_paths,
                    shared_gitignore,
                    gitignore_generation,
                    dispatch_tx,
                    thread_shutdown,
                    attach_with_start,
                    &attachment_filter,
                );
            });
        }),
    );
    let join = match join {
        Ok(join) => join,
        Err(error) => {
            slog_warn!(
                "watcher filter thread could not start for generation {generation}: {error}"
            );
            return None;
        }
    };

    let thread_id = join.thread().id();
    let mut runtime = WatcherThreadHandle::new(shutdown, join);
    #[cfg(target_os = "linux")]
    runtime.set_shared_worker(shared_filter);
    runtime.set_attached_flag(Arc::clone(&attached));
    let prepared = PreparedWatcher {
        dispatch: dispatch_rx,
        thread_id,
        runtime,
        sees_config: None,
        attached,
        attached_at,
        start,
    };
    if sync_start {
        let ready = match start_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(())) => true,
            Ok(Err(error)) => {
                slog_warn!("{error}");
                false
            }
            Err(error) => {
                slog_warn!(
                    "timed out waiting for watcher startup for generation {generation}: {error}"
                );
                false
            }
        };
        if await_backend && !ready {
            return None;
        }
    }
    Some(prepared)
}

#[cfg(test)]
pub(super) fn install_project_watcher_with<W, E, F>(
    ctx: &AppContext,
    root_path: &Path,
    extra_watch_paths: Vec<PathBuf>,
    attach: F,
) where
    W: Send + 'static,
    E: std::fmt::Display + Send + 'static,
    F: FnOnce(PathBuf, Vec<PathBuf>, crate::watcher_filter::RawEventSender) -> Result<W, E>
        + Send
        + 'static,
{
    // The OS watcher is owned by its runtime thread. Join it before installing
    // the replacement so stale filter threads cannot accumulate.
    ctx.stop_watcher_runtime();
    start_project_watcher_with(ctx, root_path, extra_watch_paths, attach);
}

pub(super) fn file_watcher_sync_start_for_test() -> bool {
    std::env::var("AFT_TEST_SYNC_FILE_WATCHER_START").is_ok_and(|value| value == "1")
}

pub(super) fn prepare_project_watcher(
    ctx: &AppContext,
    root_path: &Path,
    await_backend: bool,
) -> Option<PreparedWatcher> {
    if ctx.root_too_broad() || file_watcher_disabled_for_test() {
        return None;
    }
    // Every caller runs off the daemon's frame loop, so the walk may run here.
    ctx.reload_given_up_ignore_rules();
    let mut extra_watch_paths = external_ignore_watch_paths(ctx, root_path);
    // Watch `<root>/.cortexkit/` directly as well, so an edit to the project
    // config file is seen even when the project ignores `.cortexkit` (the
    // recursive watch may then exclude it). Without the directory, the root's
    // own config file watch covers it until the next watcher start.
    let config_dir = root_path.join(".cortexkit");
    let sees_config = config_dir.is_dir();
    if sees_config {
        extra_watch_paths.push(config_dir);
    }
    let matcher = ctx.shared_gitignore();
    let matcher_generation = ctx.gitignore_generation();
    #[cfg(target_os = "linux")]
    let repair_slot = crate::watcher_backend::watch_repair::WatchRepairSlot::default();
    #[cfg(target_os = "linux")]
    let native_repair_slot = repair_slot.clone();
    let mut prepared = prepare_project_watcher_runtime(
        ctx,
        root_path,
        extra_watch_paths,
        move |root, extra_watch_paths, tx| {
            let watcher = crate::watcher_backend::create_project_watcher(
                root,
                extra_watch_paths,
                tx,
                matcher,
                matcher_generation,
            )?;
            #[cfg(target_os = "linux")]
            watcher.install_watch_repair_slot(&native_repair_slot);
            Ok::<_, notify::Error>(watcher)
        },
        |builder, job| builder.spawn(job),
        await_backend,
    )?;
    prepared.sees_config = Some(sees_config);
    #[cfg(target_os = "linux")]
    prepared.runtime.set_watch_repair_slot(repair_slot);
    Some(prepared)
}

pub(super) fn configure_project_watcher(
    ctx: &AppContext,
    generation: u64,
    prepare: impl FnOnce(bool) -> Option<PreparedWatcher>,
) -> Option<bool> {
    let gap_epoch = ctx.watcher_gap_epoch();
    // A real gap waits for the replacement backend before requesting its
    // scan. Standalone startup installs asynchronously and scans on attach,
    // reporting the call graph as building meanwhile. Every other start
    // compares in the background.
    let gap_pending = gap_epoch & 1 != 0;
    let reconcile_on_attach = !gap_pending && ctx.standalone_watcher_reconcile_pending();
    let Some(mut prepared) = prepare(gap_pending) else {
        return ctx.run_if_subc_bound_generation(generation, || false);
    };
    if !gap_pending && !reconcile_on_attach {
        prepared
            .runtime
            .compare_after_attachment(Arc::clone(&prepared.attached_at));
    }
    // The lifecycle gate covers installation, not backend preparation.
    let published = ctx.run_if_subc_bound_generation(generation, || {
        prepared.publish(ctx, Some(gap_epoch), reconcile_on_attach)
    });
    if published == Some(true) && gap_pending {
        ctx.rescan_after_watcher_gap(generation, gap_epoch);
    }
    published
}

pub(super) fn begin_watcher_restore(ctx: &AppContext) -> Option<(u64, u64)> {
    if ctx.root_too_broad() || ctx.subc_unbound_quiesced() {
        ctx.stop_watcher_runtime();
        return None;
    }
    if ctx.watcher_runtime_active() || file_watcher_disabled_for_test() {
        return None;
    }
    if ctx.take_finished_watcher_runtime() {
        // A dead but installed watcher lost events before quiescence could
        // clear the cached artifacts. Fence them before exposing the route.
        ctx.invalidate_artifacts_after_watcher_gap();
    } else if !ctx.watcher_gap_pending() {
        ctx.mark_watcher_gap_pending();
    }
    Some((ctx.configure_generation(), ctx.watcher_gap_epoch()))
}

pub(super) fn restore_watcher(ctx: &AppContext, generation: u64, gap_epoch: u64) {
    let Some(root_path) = ctx.canonical_cache_root_opt() else {
        return;
    };
    if !root_path.is_dir() {
        return;
    }
    let Some(prepared) = prepare_project_watcher(ctx, &root_path, true) else {
        return;
    };
    if prepared.publish_if_current(ctx, generation, gap_epoch, false) == Some(true) {
        ctx.rescan_after_watcher_gap(generation, gap_epoch);
        // Config edits made while nothing watched the files are picked up
        // now; the reload compares file contents, so it is a no-op otherwise.
        crate::config_live::sync_config_watches(ctx);
        ctx.config_live().signal().request_now();
    }
}

/// Fence cached views before acknowledging a rebind, without any filesystem
/// or database work on the daemon frame loop.
#[doc(hidden)]
pub fn fence_subc_watcher_gap(ctx: &AppContext) {
    let _ = begin_watcher_restore(ctx);
}

/// Restore after the route is installed: only a bound root may rescan its
/// indexes. Filesystem and SQLite work never runs on the frame loop.
#[doc(hidden)]
pub fn restore_subc_watcher(ctx: Arc<AppContext>) {
    let Some((generation, epoch)) = begin_watcher_restore(&ctx) else {
        return;
    };
    if let Err(error) = thread::Builder::new()
        .name("aft-watcher-restore".into())
        .spawn(move || restore_watcher(&ctx, generation, epoch))
    {
        slog_warn!("watcher restoration could not start: {error}");
    }
}

/// Synchronous watcher restoration for callers outside the daemon frame loop.
#[doc(hidden)]
pub fn ensure_project_watcher(ctx: &AppContext) {
    if let Some((generation, epoch)) = begin_watcher_restore(ctx) {
        restore_watcher(ctx, generation, epoch);
    }
}

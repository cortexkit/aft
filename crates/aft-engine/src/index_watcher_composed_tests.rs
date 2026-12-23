#[test]
fn configured_context_and_filter_thread_share_root_counters() {
    let tmp = TempDir::new().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap();
    let ctx = crate::context::AppContext::new(
        crate::context::default_language_provider_factory(),
        crate::config::Config::default(),
    );
    ctx.update_config(|config| config.project_root = Some(root.clone()));
    let config = WatcherFilterConfig::new(root, None);

    config.note_raw_event_for_test();

    assert_eq!(ctx.watcher_counters().snapshot().raw_events_total, 1);
}
use crate::watcher_filter::WatcherFilterConfig;
use tempfile::TempDir;

#[test]
fn watcher_full_dispatch_channel_holds_and_merges_batches_without_blocking() {
    crate::watcher_filter::test_helpers::verify_full_dispatch_backlog(|root, rx| {
        let ctx = crate::context::AppContext::new(
            crate::context::default_language_provider_factory(),
            crate::config::Config::default(),
        );
        ctx.update_config(|config| config.project_root = Some(root.to_path_buf()));
        *ctx.watcher_rx().lock() = Some(rx);
        Box::new(move || ctx.watcher_query_has_pending_changes())
    });
}

/// Errors for one folder, through the backend, the filter and the drain.
mod folder_errors {
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crate::context::AppContext;
    use crate::runtime_drain::drain_watcher_events_bounded;
    use crate::watcher_backend::create_project_watcher;
    use crate::watcher_filter::{
        run_watcher_thread, watcher_dispatch_channel, WatcherFilterConfig, WatcherThreadHandle,
    };

    fn context(root: &Path) -> AppContext {
        let ctx = AppContext::new(
            crate::context::default_language_provider_factory(),
            crate::config::Config::default(),
        );
        ctx.update_config(|config| config.project_root = Some(root.to_path_buf()));
        ctx.set_canonical_cache_root(root.to_path_buf());
        ctx.capture_classified_watcher_forwards_for_test();
        ctx
    }

    /// Starts the real watcher of `root`, which first reports `error`.
    fn start_watcher(ctx: &AppContext, root: &Path, error: Option<notify::Error>) {
        let config = WatcherFilterConfig::new(root.to_path_buf(), None);
        let matcher = ctx.shared_gitignore();
        let generation = ctx.gitignore_generation();
        let (tx, rx) = watcher_dispatch_channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let attached = Arc::new(AtomicBool::new(false));
        let backend_attached = Arc::clone(&attached);
        let (ready_tx, ready) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            let backend_matcher = matcher.clone();
            let backend_generation = generation.clone();
            run_watcher_thread(
                config,
                Vec::new(),
                matcher,
                generation,
                tx,
                thread_shutdown,
                |root, extra_paths, raw| {
                    let backend = create_project_watcher(
                        root,
                        extra_paths,
                        raw.clone(),
                        backend_matcher,
                        backend_generation,
                    )?;
                    if let Some(error) = error {
                        raw.send(Err(error)).unwrap();
                    }
                    backend_attached.store(true, Ordering::Release);
                    ready_tx.send(()).unwrap();
                    Ok::<_, notify::Error>(backend)
                },
            );
        });
        // As configure does it, so that the first drain after the start compares
        // the index with the files.
        let thread_id = join.thread().id();
        let runtime = WatcherThreadHandle::new(shutdown, join);
        assert!(ctx.install_watcher_runtime_with_thread_id(
            rx,
            runtime,
            thread_id,
            None,
            Some(attached)
        ));
        ready.recv_timeout(Duration::from_secs(30)).unwrap();
    }

    fn watcher_unavailable(ctx: &AppContext) -> bool {
        ctx.degraded_reasons()
            .iter()
            .any(|reason| reason == "watcher_unavailable")
    }

    #[test]
    fn an_error_for_the_project_root_stops_the_watcher() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let error = notify::Error::io(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .add_path(root.clone());
        let ctx = context(&root);
        start_watcher(&ctx, &root, Some(error));
        let deadline = Instant::now() + Duration::from_secs(30);
        while !watcher_unavailable(&ctx) {
            assert!(
                Instant::now() < deadline,
                "the error for the root was not reported"
            );
            drain_watcher_events_bounded(&ctx, usize::MAX);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!ctx.watcher_runtime_active());
    }

    #[cfg(target_os = "linux")]
    mod closed_mount_tests;

    // Windows has no permission bits that make a folder unreadable.
    #[cfg(unix)]
    mod unreadable {
        use std::fs;
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        use std::path::PathBuf;

        use super::*;

        /// Lets the temporary folder be removed when a test fails.
        struct Readable(PathBuf);

        impl Drop for Readable {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o700));
            }
        }

        fn runs_as_root() -> bool {
            // SAFETY: geteuid has no arguments and does not access caller memory.
            unsafe { libc::geteuid() == 0 }
        }

        /// Drains until the watcher has reported `expected`.
        fn wait_for(ctx: &AppContext, expected: &Path) {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                drain_watcher_events_bounded(ctx, usize::MAX);
                assert!(!watcher_unavailable(ctx), "one folder stopped the watcher");
                assert!(ctx.watcher_runtime_active());
                if ctx
                    .take_classified_watcher_forwards_for_test()
                    .iter()
                    .flatten()
                    .any(|path| path == expected)
                {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "{} was not reported",
                    expected.display()
                );
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        #[test]
        fn a_new_unreadable_folder_does_not_stop_the_watcher() {
            if runs_as_root() {
                return; // Root can open a mode-000 folder.
            }
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let sibling = root.join("sibling");
            fs::create_dir(&sibling).unwrap();
            let ctx = context(&root);
            start_watcher(&ctx, &root, None);
            assert!(!watcher_unavailable(&ctx));

            let hidden = root.join("hidden");
            fs::DirBuilder::new().mode(0o000).create(&hidden).unwrap();
            let _readable = Readable(hidden.clone());
            wait_for(&ctx, &hidden);
            let first = sibling.join("first.rs");
            fs::write(&first, "fn first() {}\n").unwrap();
            wait_for(&ctx, &first);

            fs::remove_dir(&hidden).unwrap();
            wait_for(&ctx, &hidden);
            let second = sibling.join("second.rs");
            fs::write(&second, "fn second() {}\n").unwrap();
            wait_for(&ctx, &second);
        }

        #[test]
        fn an_unreadable_folder_leaves_the_index_until_its_permissions_change() {
            if runs_as_root() {
                return; // Root can open a mode-000 folder.
            }
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let hidden = root.join("hidden");
            fs::create_dir(&hidden).unwrap();
            fs::write(hidden.join("seed.rs"), "fn seed() {}\n").unwrap();
            fs::write(root.join("sibling.rs"), "fn sibling() {}\n").unwrap();
            let ctx = context(&root);
            ctx.update_config(|config| config.indexes.trigram = true);
            crate::index_test_binding::serve_text_index_for_test(&ctx);
            let checkout = ctx.data_checkout().unwrap();
            let holds = |path: &str| {
                let view = checkout.view().unwrap();
                view.current_state().get(path.as_bytes()).is_some()
            };
            assert!(holds("hidden/seed.rs"));

            fs::set_permissions(&hidden, fs::Permissions::from_mode(0o000)).unwrap();
            let _readable = Readable(hidden.clone());
            crate::runtime_drain::standalone_root_configured(&ctx);
            start_watcher(&ctx, &root, None);
            let deadline = Instant::now() + Duration::from_secs(30);
            while holds("hidden/seed.rs") {
                assert!(Instant::now() < deadline, "the records stayed");
                drain_watcher_events_bounded(&ctx, usize::MAX);
                assert!(!watcher_unavailable(&ctx), "one folder stopped the watcher");
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(holds("sibling.rs"));

            // The first file can be found by listing the folder. Only a watch
            // reports the second.
            fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
            for name in ["first.rs", "second.rs"] {
                let path = hidden.join(name);
                fs::write(&path, "fn later() {}\n").unwrap();
                wait_for(&ctx, &path);
            }
            // Only the inotify backend lists the folder again after the change.
            #[cfg(target_os = "linux")]
            assert!(holds("hidden/seed.rs"));
            assert!(holds("hidden/first.rs"));
            assert!(holds("hidden/second.rs"));
        }
    }
}

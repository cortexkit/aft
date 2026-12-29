//! Recover directory children, retaining deletion hints from late notifications.

use super::*;

const ENTRY_LIMIT: usize = 1024;
const TIME_LIMIT: Duration = Duration::from_millis(200);

#[derive(Debug)]
pub(super) struct Failure {
    pub(super) reason: &'static str,
    pub(super) entries: usize,
    path: PathBuf,
}

impl Failure {
    pub(super) fn report(&self, config: &WatcherFilterConfig) {
        config.counters.note_directory_walk_fallback();
        crate::slog_info!(
            "watcher subtree fallback root={:?} path={:?} reason={} entries={}",
            config.project_root,
            self.path,
            self.reason,
            self.entries
        );
    }
}

struct Budget {
    limit: usize,
    deadline: Option<Instant>,
    entries: usize,
}

impl Budget {
    fn check(&self) -> Result<(), &'static str> {
        if self.entries >= self.limit {
            Err("entry_limit")
        } else if self
            .deadline
            .is_some_and(|deadline| Instant::now() >= deadline)
        {
            Err("time_limit")
        } else {
            Ok(())
        }
    }

    fn next<I: Iterator>(&mut self, iterator: &mut I) -> Result<Option<I::Item>, &'static str> {
        self.check()?;
        let entry = iterator.next();
        self.entries += usize::from(entry.is_some());
        Ok(entry)
    }
}

pub(super) fn expand(
    config: &WatcherFilterConfig,
    matcher: &SharedGitignore,
    event: &notify::Event,
    intake: &mut intake::Intake,
) -> Result<Vec<PathBuf>, Failure> {
    expand_with_limits(
        config,
        matcher,
        event,
        intake,
        ENTRY_LIMIT,
        arrival_deadline(),
    )
}

fn arrival_deadline() -> Option<Instant> {
    let now = Instant::now();
    // Windows watcher tests can exercise subtree work independently of scheduling, or
    // force expiry without delaying the watcher. Both retain the entry cap.
    #[cfg(all(windows, feature = "test-hooks"))]
    match std::env::var_os("AFT_TEST_WATCHER_DIRECTORY_ARRIVAL_DEADLINE").as_deref() {
        Some(mode) if mode == "no_expiry" => return None,
        Some(mode) if mode == "expired" => return Some(now),
        _ => {}
    }
    Some(now + TIME_LIMIT)
}

fn expand_with_limits(
    config: &WatcherFilterConfig,
    matcher: &SharedGitignore,
    event: &notify::Event,
    intake: &mut intake::Intake,
    limit: usize,
    deadline: Option<Instant>,
) -> Result<Vec<PathBuf>, Failure> {
    let mut budget = Budget {
        limit,
        deadline,
        entries: 0,
    };
    let mut changes = Vec::new();
    let held = held::HeldPaths::below(&config.project_root);
    let worktrees = NestedWorktreeBoundary::for_root(&config.project_root);
    for path in &event.paths {
        // Control markers never start a directory discovery.
        if crate::watcher_markers::is_marker_path(path) {
            continue;
        }
        // Use the same root-relative rules as ordinary watcher paths before
        // opening a directory. The boundary also rejects symlinked parents.
        if intake.skip_high_churn(&config.project_root, path) {
            continue;
        }
        let path = intake.canonicalize(&config.project_root, path.clone());
        if !path.starts_with(&config.project_root) {
            continue;
        }
        // Its parent's arrival has just listed it, and files created since
        // report themselves. A folder that was moved here, or that became
        // readable, is listed again.
        if matches!(event.kind, notify::EventKind::Create(_)) && intake.was_listed(&path) {
            config.counters.note_directory_arrival();
            continue;
        }
        if path_is_ignored_within(&worktrees, matcher, &path, &config.project_root, true) {
            if held.holds(&path) {
                changes.push(path);
            }
            continue;
        }
        config.counters.note_directory_arrival();
        let reconcile = matches!(
            event.kind,
            notify::EventKind::Modify(notify::event::ModifyKind::Name(_))
        ) && held.holds(&path);
        let result = scan(
            config,
            matcher,
            &worktrees,
            &path,
            reconcile,
            &mut budget,
            &mut changes,
            intake,
        );
        if let Err(reason) = result {
            return Err(Failure {
                reason,
                entries: budget.entries,
                path,
            });
        }
    }
    Ok(changes)
}

fn scan(
    config: &WatcherFilterConfig,
    matcher: &SharedGitignore,
    worktrees: &NestedWorktreeBoundary,
    arrival: &Path,
    reconcile: bool,
    budget: &mut Budget,
    changes: &mut Vec<PathBuf>,
    intake: &mut intake::Intake,
) -> Result<(), &'static str> {
    let boundary = WatcherWalkBoundary::for_root(&config.project_root).ok_or("root_unavailable")?;
    let mut directories = VecDeque::from([arrival.to_path_buf()]);
    let mut initial = true;
    while let Some(directory) = directories.pop_front() {
        budget.check()?;
        match boundary.classify(&directory).0 {
            ExclusionPathKind::External => continue,
            ExclusionPathKind::Absent => {
                // Notifications can outlive a short-lived directory. Its absence
                // is a normal deletion, not evidence that watcher coverage was lost.
                changes.push(directory);
                continue;
            }
            ExclusionPathKind::LocalDirectory => {}
            _ => return Err("directory_unavailable"),
        }
        let mut entries = match exclusion_read_dir(&directory) {
            Ok(entries) => entries,
            // A rescan of the whole root could not read a refused directory either.
            Err(error)
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                ) =>
            {
                changes.push(directory);
                continue;
            }
            Err(_) => return Err("read_error"),
        };
        // An empty arrival needs only this one-entry probe. Do not start a
        // subtree walk: any later file creation has its own native event.
        let mut entry = budget.next(&mut entries)?;
        if initial {
            initial = false;
            // The current files cannot tell the index which old files departed.
            // Keep the renamed directory too, so the index compares its subtree.
            if reconcile {
                changes.push(directory.clone());
            }
            if entry.is_none() {
                config.counters.note_empty_directory();
                return Ok(());
            }
            config.counters.note_directory_walk();
        }
        let mut complete = true;
        while let Some(found) = entry {
            let found = match found {
                Ok(found) => found,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    changes.push(directory.clone());
                    complete = false;
                    break;
                }
                Err(_) => return Err("read_error"),
            };
            let path = found.path();
            if crate::watcher_markers::is_marker_path(&path) {
                entry = budget.next(&mut entries)?;
                continue;
            }
            let kind = match found.file_type() {
                Ok(kind) => Some(kind),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    changes.push(path.clone());
                    None
                }
                Err(_) => return Err("read_error"),
            };
            if let Some(kind) = kind {
                if kind.is_dir() && !kind.is_symlink() {
                    if !path_is_ignored_within(
                        worktrees,
                        matcher,
                        &path,
                        &config.project_root,
                        true,
                    ) {
                        directories.push_back(path);
                    }
                } else if kind.is_file()
                    && !kind.is_symlink()
                    && !path_is_ignored_within(
                        worktrees,
                        matcher,
                        &path,
                        &config.project_root,
                        false,
                    )
                {
                    changes.push(path);
                }
            }
            // Check before advancing even for ignored entries and directories;
            // counting only the files kept would leave wide trees unbounded.
            entry = budget.next(&mut entries)?;
        }
        if complete {
            intake.note_listed(directory);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> (tempfile::TempDir, WatcherFilterConfig, SharedGitignore) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let config = WatcherFilterConfig::new(root.clone(), None);
        let mut builder = ignore::gitignore::GitignoreBuilder::new(&root);
        builder.add_line(None, "ignored/").unwrap();
        builder.add_line(None, "*.skip").unwrap();
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        (temp, config, matcher)
    }

    fn arrival(path: &Path) -> notify::Event {
        notify::Event::new(notify::EventKind::Create(notify::event::CreateKind::Folder))
            .set_info(DIRECTORY_ARRIVAL_INFO)
            .add_path(path.to_path_buf())
    }

    #[test]
    fn directory_arrival_replaces_old_callers_in_the_ready_index() {
        check_replacement_callers(false);
    }

    #[cfg(target_os = "macos")]
    #[test]
    #[ignore = "requires a live macOS FSEvents service"]
    fn fsevents_directory_replacement_replaces_old_callers_in_the_ready_index() {
        check_replacement_callers(true);
    }

    fn check_replacement_callers(native: bool) {
        use crate::data_layer::callgraph_store_adapter::callers_result;
        use crate::data_layer::runtime::{DataCheckout, Fresh};

        let (temp, _, _) = fixture();
        let base = temp.path().canonicalize().unwrap();
        let root = base.join("project");
        let folder = root.join("src");
        fs::create_dir_all(&folder).unwrap();
        let target = root.join("lib.ts");
        fs::write(&target, "export function target() {}\n").unwrap();
        let caller = |name| {
            format!("import {{target}} from '../lib';\nexport function {name}() {{target();}}\n")
        };
        fs::write(folder.join("old.ts"), caller("departed")).unwrap();
        let checkout = DataCheckout::open(&root, &base.join("store"), None).unwrap();
        let callers = || {
            let Fresh::Ready(view) = checkout.fresh_view(Duration::from_secs(30)) else {
                panic!("call graph did not reach Ready");
            };
            callers_result(&view.callgraph(), &target, "target", 1, true).unwrap()
        };
        let initial = callers();
        assert_eq!(initial.total_callers, 1, "{initial:?}");
        assert!(format!("{initial:?}").contains("departed"));

        let (tx, rx) = watcher_dispatch_channel();
        let (raw_tx, raw_rx) = raw_event_channel();
        let shutdown = Arc::new(AtomicBool::new(false));
        let matcher = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(0));
        let mut filter = WatcherFilterThread::new(
            WatcherFilterConfig::new(root.clone(), None),
            Arc::clone(&matcher),
            Arc::clone(&generation),
            tx,
            Arc::clone(&shutdown),
        );
        let worker = thread::spawn(move || filter.run(raw_rx));
        #[cfg(target_os = "macos")]
        let watcher = native.then(|| {
            crate::watcher_backend::ProjectWatcher::create(
                root.clone(),
                Vec::new(),
                raw_tx.clone(),
                matcher,
                generation,
            )
            .unwrap()
        });
        let wait_for_cookie = |name: &str| {
            let cookie = root.join(name);
            fs::write(&cookie, b"").unwrap();
            if !native {
                raw_tx
                    .send(Ok(notify::Event::new(notify::EventKind::Create(
                        notify::event::CreateKind::File,
                    ))
                    .add_path(cookie.clone())))
                    .unwrap();
            }
            let mut observed = Vec::new();
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                match rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                {
                    WatcherDispatchEvent::Paths(paths)
                    | WatcherDispatchEvent::ContentOnlyPaths(paths)
                    | WatcherDispatchEvent::PathsWithRemovals { paths, .. } => {
                        observed.extend(paths)
                    }
                    WatcherDispatchEvent::CookieObserved(path) if path == cookie => {
                        return observed
                    }
                    // macOS can report one file more than once.
                    WatcherDispatchEvent::CookieObserved(_) => {}
                    event => panic!("unexpected dispatch: {event:?}"),
                }
            }
        };
        wait_for_cookie(".aft-cookie-123-ready");

        let incoming = base.join("incoming");
        fs::create_dir(&incoming).unwrap();
        fs::write(incoming.join("new.ts"), caller("arrived")).unwrap();
        fs::rename(&folder, base.join("outgoing")).unwrap();
        fs::rename(&incoming, &folder).unwrap();
        if !native {
            raw_tx
                .send(Ok(notify::Event::new(notify::EventKind::Modify(
                    notify::event::ModifyKind::Name(notify::event::RenameMode::Any),
                ))
                .set_info(DIRECTORY_ARRIVAL_INFO)
                .add_path(folder.clone())))
                .unwrap();
        }
        let paths = wait_for_cookie(".aft-cookie-123-replaced");
        #[cfg(target_os = "macos")]
        drop(watcher);
        shutdown.store(true, Ordering::SeqCst);
        drop(raw_tx);
        worker.join().unwrap();

        checkout.note_paths(&paths);
        let refreshed = callers();
        assert_eq!(refreshed.total_callers, 1, "{refreshed:?}; paths={paths:?}");
        assert!(format!("{refreshed:?}").contains("arrived"));
        if !native {
            assert!(paths.contains(&folder.join("new.ts")), "{paths:?}");
        }
    }

    #[test]
    fn directory_arrival_skips_marker_folders() {
        let (_temp, config, matcher) = fixture();
        for name in [".aft-flush-123-45", ".aft-cookie-123-nonce"] {
            let marker = config.project_root.join(name);
            fs::create_dir(&marker).unwrap();
            fs::write(marker.join("inside.rs"), b"source").unwrap();
            super::super::EXCLUSION_TEST_OPENS.with(|opens| opens.borrow_mut().clear());
            assert!(expand(
                &config,
                &matcher,
                &arrival(&marker),
                &mut intake::Intake::default(),
            )
            .unwrap()
            .is_empty());
            assert!(super::super::EXCLUSION_TEST_OPENS.with(|opens| opens.borrow().is_empty()));
        }

        // Even when a parent listing meets a marker folder, it neither enters
        // nor opens it, wherever in the tree the marker-named folder stands.
        let parent = config.project_root.join("parent");
        fs::create_dir(&parent).unwrap();
        let marker_child = parent.join(".aft-cookie-123-child");
        fs::create_dir(&marker_child).unwrap();
        fs::write(marker_child.join("hidden.rs"), b"source").unwrap();
        fs::write(parent.join("visible.rs"), b"source").unwrap();
        super::super::EXCLUSION_TEST_OPENS.with(|opens| opens.borrow_mut().clear());
        assert_eq!(
            expand(
                &config,
                &matcher,
                &arrival(&parent),
                &mut intake::Intake::default(),
            )
            .unwrap(),
            vec![parent.join("visible.rs")]
        );
        let opened = super::super::EXCLUSION_TEST_OPENS.with(|opens| opens.borrow().clone());
        assert!(!opened.contains(&marker_child), "{opened:?}");
    }

    #[test]
    fn directory_arrival_empty_probe_does_not_start_a_walk() {
        let (_temp, config, matcher) = fixture();
        let path = config.project_root.join("empty");
        fs::create_dir(&path).unwrap();
        assert!(expand(
            &config,
            &matcher,
            &arrival(&path),
            &mut intake::Intake::default()
        )
        .unwrap()
        .is_empty());
        let counts = config.counters.snapshot();
        assert_eq!(counts.directory_arrivals_total, 1);
        assert_eq!(counts.directory_empty_total, 1);
        assert_eq!(counts.directory_subtree_walks_total, 0);
        assert_eq!(counts.directory_walk_fallbacks_total, 0);
    }

    #[test]
    fn directory_arrival_scans_only_its_subtree_and_prunes_ignored_and_infra() {
        let (_temp, config, matcher) = fixture();
        let path = config.project_root.join("incoming");
        for name in ["src", "ignored", "target"] {
            fs::create_dir_all(path.join(name)).unwrap();
            fs::write(path.join(name).join("file.rs"), b"source").unwrap();
        }
        fs::write(config.project_root.join("sibling.rs"), b"sibling").unwrap();
        super::super::EXCLUSION_TEST_OPENS.with(|opens| opens.borrow_mut().clear());
        let files = expand(
            &config,
            &matcher,
            &arrival(&path),
            &mut intake::Intake::default(),
        )
        .unwrap();
        assert_eq!(files, vec![path.join("src/file.rs")]);
        // Filtering the returned files is not enough: excluded subtrees must
        // never be opened, or they could consume the whole discovery budget.
        let opened = super::super::EXCLUSION_TEST_OPENS.with(|opens| opens.borrow().clone());
        assert_eq!(opened, vec![path.clone(), path.join("src")]);
        assert_eq!(config.counters.snapshot().directory_subtree_walks_total, 1);
    }

    #[test]
    fn directory_arrival_limit_counts_ignored_entries_before_advancing() {
        let (_temp, config, matcher) = fixture();
        let path = config.project_root.join("incoming");
        fs::create_dir(&path).unwrap();
        for i in 0..8 {
            fs::write(path.join(format!("{i}.skip")), b"ignored").unwrap();
        }
        let error = expand_with_limits(
            &config,
            &matcher,
            &arrival(&path),
            &mut intake::Intake::default(),
            3,
            None,
        )
        .unwrap_err();
        assert_eq!(error.reason, "entry_limit");
        assert_eq!(error.entries, 3);
        error.report(&config);
        assert_eq!(config.counters.snapshot().directory_walk_fallbacks_total, 1);
    }

    #[test]
    fn directory_arrival_expired_budget_does_not_advance_the_iterator() {
        for (limit, deadline, reason) in [
            (0, Instant::now() + Duration::from_secs(5), "entry_limit"),
            (8, Instant::now() - Duration::from_secs(1), "time_limit"),
        ] {
            let advances = std::cell::Cell::new(0);
            let mut entries = (0..10).inspect(|_| advances.set(advances.get() + 1));
            let mut budget = Budget {
                limit,
                deadline: Some(deadline),
                entries: 0,
            };
            assert_eq!(budget.next(&mut entries).unwrap_err(), reason);
            assert_eq!(advances.get(), 0);
        }
    }

    #[test]
    fn directory_arrival_failure_is_not_a_successful_partial_listing() {
        let (_temp, config, matcher) = fixture();
        let not_directory = config.project_root.join("not-a-directory");
        fs::write(&not_directory, b"replacement file").unwrap();
        let error = expand(
            &config,
            &matcher,
            &arrival(&not_directory),
            &mut intake::Intake::default(),
        )
        .unwrap_err();
        assert_eq!(error.reason, "directory_unavailable");
        error.report(&config);
        assert_eq!(config.counters.snapshot().directory_walk_fallbacks_total, 1);
    }

    #[test]
    fn directory_arrival_that_vanished_is_a_normal_changed_path() {
        let (_temp, config, matcher) = fixture();
        let vanished = config.project_root.join("short-lived");
        fs::create_dir(&vanished).unwrap();
        fs::remove_dir(&vanished).unwrap();
        assert_eq!(
            expand(
                &config,
                &matcher,
                &arrival(&vanished),
                &mut intake::Intake::default()
            )
            .unwrap(),
            vec![vanished]
        );
        let counts = config.counters.snapshot();
        assert_eq!(counts.directory_subtree_walks_total, 0);
        assert_eq!(counts.directory_walk_fallbacks_total, 0);
    }

    #[cfg(unix)]
    #[test]
    fn directory_arrival_that_cannot_be_read_is_a_normal_changed_path() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        // SAFETY: geteuid has no arguments and does not access caller memory.
        if unsafe { libc::geteuid() } == 0 {
            return; // Root can list a mode-000 directory.
        }
        let (_temp, config, matcher) = fixture();
        let hidden = config.project_root.join("hidden");
        fs::DirBuilder::new().mode(0o000).create(&hidden).unwrap();
        let result = expand_with_limits(
            &config,
            &matcher,
            &arrival(&hidden),
            &mut intake::Intake::default(),
            ENTRY_LIMIT,
            None,
        );
        fs::set_permissions(&hidden, fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(result.unwrap(), vec![hidden]);
        let counts = config.counters.snapshot();
        assert_eq!(counts.directory_walk_fallbacks_total, 0);
    }

    #[cfg(unix)]
    #[test]
    fn directory_arrival_never_follows_a_child_symlink() {
        let (_temp, config, matcher) = fixture();
        let external = tempfile::tempdir().unwrap();
        fs::write(external.path().join("trap.rs"), b"external").unwrap();
        let path = config.project_root.join("incoming");
        fs::create_dir(&path).unwrap();
        std::os::unix::fs::symlink(external.path(), path.join("linked")).unwrap();
        assert!(expand(
            &config,
            &matcher,
            &arrival(&path),
            &mut intake::Intake::default()
        )
        .unwrap()
        .is_empty());
    }

    /// Nested folders of a copied tree arrive one by one after their parent,
    /// whose listing has read them all.
    #[test]
    fn a_folder_listed_through_its_parent_is_not_listed_again_in_the_window() {
        let (_temp, config, matcher) = fixture();
        let copied = config.project_root.join("copied");
        let nested = copied.join("a/b");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("deep.rs"), "").unwrap();
        let opened = || super::super::EXCLUSION_TEST_OPENS.with(|opens| opens.take().len());
        let mut intake = intake::Intake::default();
        let mut expand = |event: &notify::Event| {
            intake.note_event(&event.kind, true);
            let files = expand(&config, &matcher, event, &mut intake).unwrap();
            (files, opened())
        };
        opened();
        assert_eq!(expand(&arrival(&copied)), (vec![nested.join("deep.rs")], 3));
        assert_eq!(expand(&arrival(&copied.join("a"))), (vec![], 0));
        assert_eq!(expand(&arrival(&nested)), (vec![], 0));
        assert_eq!(config.counters.snapshot().directory_arrivals_total, 3);

        // Another folder was moved to the name.
        fs::rename(&nested, config.project_root.join("moved")).unwrap();
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("other.rs"), "").unwrap();
        let mut moved = arrival(&nested);
        moved.kind = notify::EventKind::Modify(notify::event::ModifyKind::Name(
            notify::event::RenameMode::To,
        ));
        assert_eq!(expand(&moved), (vec![nested.join("other.rs")], 1));

        // It was removed and created again.
        fs::remove_dir_all(&nested).unwrap();
        fs::create_dir(&nested).unwrap();
        fs::write(nested.join("third.rs"), "").unwrap();
        intake.note_event(
            &notify::EventKind::Remove(notify::event::RemoveKind::Folder),
            true,
        );
        let files = super::expand(&config, &matcher, &arrival(&nested), &mut intake).unwrap();
        assert_eq!(files, [nested.join("third.rs")]);

        // The window has ended.
        intake.forget_window();
        let files = super::expand(&config, &matcher, &arrival(&nested), &mut intake).unwrap();
        assert_eq!(files, [nested.join("third.rs")]);
    }

    /// A folder that was listed and is a link out of the project by the time
    /// its own arrival is handled lets nothing in.
    #[cfg(unix)]
    #[test]
    fn a_listed_folder_swapped_for_a_link_lets_no_foreign_file_in() {
        let (_temp, config, matcher) = fixture();
        let external = tempfile::tempdir().unwrap();
        let external = external.path().canonicalize().unwrap();
        fs::write(external.join("foreign.rs"), "").unwrap();
        let copied = config.project_root.join("copied");
        let nested = copied.join("nested");
        fs::create_dir_all(&nested).unwrap();
        fs::write(nested.join("own.rs"), "").unwrap();
        let mut intake = intake::Intake::default();
        let files = expand(&config, &matcher, &arrival(&copied), &mut intake).unwrap();
        assert_eq!(files, [nested.join("own.rs")]);
        fs::remove_dir_all(&nested).unwrap();
        std::os::unix::fs::symlink(&external, &nested).unwrap();
        // Before its removal is reported, and after.
        for removed in [false, true] {
            if removed {
                intake.note_event(
                    &notify::EventKind::Remove(notify::event::RemoveKind::Folder),
                    true,
                );
            }
            let files = expand(&config, &matcher, &arrival(&nested), &mut intake).unwrap();
            assert!(files.is_empty(), "{files:?}");
        }
    }

    /// The folders a listing looks up for a `.git` entry are looked up once.
    #[test]
    fn one_arrival_checks_each_folder_for_a_nested_worktree_once() {
        let (_temp, config, matcher) = fixture();
        let copied = config.project_root.join("copied/deep/tree");
        fs::create_dir_all(&copied).unwrap();
        for file in 0..20 {
            fs::write(copied.join(format!("file{file}.rs")), "").unwrap();
        }
        let checks = crate::project_content::worktree_checks_for_test;
        let before = checks();
        let files = expand(
            &config,
            &matcher,
            &arrival(&config.project_root.join("copied")),
            &mut intake::Intake::default(),
        )
        .unwrap();
        assert_eq!(files.len(), 20);
        // Three folders and twenty files.
        assert_eq!(checks() - before, 23);

        let raw = files.into_iter().collect::<BTreeSet<_>>();
        let before = checks();
        let filtered = filter_canonical_paths(&config, &matcher, raw);
        assert_eq!(filtered.changed.len(), 20);
        assert_eq!(checks() - before, 23, "one memory for the whole batch");
    }
}

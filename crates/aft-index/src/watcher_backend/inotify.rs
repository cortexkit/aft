use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use notify::event::{CreateKind, Flag, MetadataKind, ModifyKind, RenameMode};
use notify::{ErrorKind, Event, EventKind, RecursiveMode};

#[cfg(test)]
mod isolation_tests;
mod native;
use native::NativeWatcher;

use super::mailbox::{self, Message, Wake};
use super::watch_repair::{BackendWatchRepair, WatchRepairSlot};
use super::workers::{self, Turn};
use crate::watcher_filter::{
    derive_watcher_exclusion_plan, start_watcher_rebuild, watch_error,
    watcher_directory_is_ignored_by_matcher, watcher_exclusion_paths,
    watcher_path_is_ignored_by_matcher, ExclusionPlanUnavailable, SharedGitignore,
    WATCHER_EXCLUSION_LIMIT,
};

const PENDING_WORK_POLL_INTERVAL: Duration = Duration::from_millis(50);
const REPAIR_RETRY_DELAY: Duration = Duration::from_millis(250);
const REPAIR_RETRY_MAX: Duration = Duration::from_secs(8);
/// Most files reported for one batch of newly watched directories. Past it
/// the backend asks for a rescan instead of a partial list.
const NEW_DIRECTORY_FILE_CAP: usize = 4_096;
/// Longest one enumeration of newly watched directories may take before the
/// backend gives up and asks for a rescan.
const NEW_DIRECTORY_SCAN_BUDGET: Duration = Duration::from_millis(200);
/// How long files found in a new directory wait for the kernel's own events
/// for the same paths before they are reported.
const NEW_DIRECTORY_REPORT_DELAY: Duration = Duration::from_millis(100);

#[doc(hidden)]
pub struct ProjectWatcher {
    shutdown: Arc<AtomicBool>,
    wake: Arc<Wake>,
    repair: Arc<BackendWatchRepair>,
    worker: workers::Signal,
    watched_directory_count: Arc<AtomicUsize>,
    #[cfg(test)]
    native_sender: mailbox::NativeSender,
}

impl ProjectWatcher {
    pub(crate) fn create(
        root: PathBuf,
        extra_watch_paths: Vec<PathBuf>,
        tx: impl Into<crate::watcher_filter::RawEventSender>,
        matcher: SharedGitignore,
        matcher_generation: Arc<AtomicU64>,
    ) -> notify::Result<Self> {
        Self::create_with_watch(
            root,
            extra_watch_paths,
            tx,
            matcher,
            matcher_generation,
            |watcher, path| watcher.watch(path, RecursiveMode::NonRecursive),
        )
    }

    fn create_with_watch<F>(
        root: PathBuf,
        extra_watch_paths: Vec<PathBuf>,
        tx: impl Into<crate::watcher_filter::RawEventSender>,
        matcher: SharedGitignore,
        matcher_generation: Arc<AtomicU64>,
        watch: F,
    ) -> notify::Result<Self>
    where
        F: FnMut(&mut NativeWatcher, &Path) -> notify::Result<()> + Send + 'static,
    {
        Self::create_with_plan(
            root,
            extra_watch_paths,
            tx,
            matcher,
            matcher_generation,
            watch,
            |root, matcher| {
                derive_watcher_exclusion_plan(root, matcher, Some(WATCHER_EXCLUSION_LIMIT))
            },
        )
    }

    fn create_with_plan<F, P>(
        root: PathBuf,
        extra_watch_paths: Vec<PathBuf>,
        tx: impl Into<crate::watcher_filter::RawEventSender>,
        matcher: SharedGitignore,
        matcher_generation: Arc<AtomicU64>,
        mut watch: F,
        mut derive: P,
    ) -> notify::Result<Self>
    where
        F: FnMut(&mut NativeWatcher, &Path) -> notify::Result<()> + Send + 'static,
        P: FnMut(
                &Path,
                &SharedGitignore,
            ) -> Result<
                crate::watcher_filter::WatcherExclusionPlan,
                crate::watcher_filter::ExclusionPlanUnavailable,
            > + Send
            + 'static,
    {
        let tx = tx.into();
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        tx.set_attachment_root(&root);
        // The watch set below describes the matcher at this generation. Capture
        // it here, not on the backend thread: a bump between spawn and the
        // thread's first instruction would otherwise be read as "already
        // observed" and the rebuild it requires would never run.
        let (backend_tx, backend_rx, wake) = mailbox::channel();
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
        let repair = Arc::new(BackendWatchRepair::default());
        let thread_repair = repair.clone();
        let generation = counters.register_matcher_wake(&matcher_generation, &wake);
        let mut planning = crate::watcher_filter::WatcherExclusionRetry::default();
        let outcome = planning
            .attempt(&root, generation, &counters, || derive(&root, &matcher))
            .expect("initial exclusion attempt is due");
        let observed_generation = outcome.is_ok().then_some(generation);
        let plan = outcome.unwrap_or_default();
        let exclusions = plan.selected;
        let exclusion_state = crate::watcher_filter::WatcherExclusionPaths::new(&root, &exclusions);
        let exclusion_paths = exclusion_state.paths();
        super::log_exclusions(&root, &exclusions, generation);

        #[cfg(test)]
        let drop_create = tests::DROP_CREATE.take();
        #[cfg(test)]
        let allow_native_path = tests::ALLOW_NATIVE_PATH.take();
        #[cfg(test)]
        let native_sender = backend_tx.clone();
        #[cfg(test)]
        let repair_started = tests::REPAIR_STARTED.take();
        let failure = backend_tx.clone();
        let mut watcher = NativeWatcher::new(
            move |event: notify::Result<Event>| {
                #[cfg(test)]
                if allow_native_path.as_ref().is_some_and(|path| {
                    !event.as_ref().is_ok_and(|event| event.paths.contains(path))
                }) {
                    return;
                }
                #[cfg(test)]
                let event = tests::replace_create_with_overflow(event, drop_create.as_deref());
                let _ = backend_tx.send(event);
            },
            move |error| failure.fail(error),
        )?;
        counters.set_backend_exclusions(
            observed_generation.unwrap_or(0),
            exclusion_paths.clone(),
            watcher_exclusion_paths(&plan.dropped),
        );
        let boundary = exclusion_state
            .boundary()
            .ok_or_else(|| notify::Error::path_not_found().add_path(root.clone()))?;
        let InitialRegistration {
            watched: installed,
            mut gaps,
        } = register_initial_tree(boundary, &matcher, &exclusion_paths, &mut |directory| {
            watch_directory(&mut watcher, directory, &mut watch, &counters)
        })?;
        let mut watched_directories = installed;
        let git_directory = root.join(".git");
        let mut git_watched = watched_directories.contains_key(&git_directory);
        for path in extra_watch_paths {
            let exists = match path.try_exists() {
                Ok(exists) => exists,
                Err(error) => {
                    gaps.push(super::CoverageGap {
                        path: path.clone(),
                        kind: super::CoverageGapKind::MetadataFailed(error.kind()),
                    });
                    if path == git_directory {
                        git_watched = false;
                    }
                    continue;
                }
            };
            if exists {
                let watched = match watch_directory(&mut watcher, &path, &mut watch, &counters) {
                    Ok(watched) => watched,
                    Err(error) if fatal_watch_error(&error) => return Err(error),
                    Err(error) => {
                        let kind = match &error.kind {
                            ErrorKind::Io(error) => error.kind(),
                            _ => std::io::ErrorKind::Other,
                        };
                        gaps.push(super::CoverageGap {
                            path: path.clone(),
                            kind: super::CoverageGapKind::WatchFailed(kind),
                        });
                        if path == git_directory {
                            git_watched = false;
                        }
                        continue;
                    }
                };
                if !watched {
                    gaps.push(super::CoverageGap {
                        path: path.clone(),
                        kind: super::CoverageGapKind::WatchLost,
                    });
                }
                if path == git_directory {
                    git_watched = watched;
                }
            }
        }
        // Edits in a directory inotify couldn't watch reach the index only at
        // the next rescan, so name the gaps where an operator will look.
        counters.set_reporting_incomplete(!gaps.is_empty());
        // One the rules leave out, such as `.git`, is not tried again and stays
        // a gap.
        let uncovered = gaps
            .iter()
            .filter_map(directory_to_retry)
            .filter(|directory| {
                directory.starts_with(&root)
                    && !watcher_directory_is_ignored_by_matcher(&matcher, directory, &root)
            })
            .map(Path::to_path_buf)
            .collect::<BTreeSet<_>>();
        // One path can have two gaps: `.cortexkit` is in the tree and is also
        // watched directly.
        let unwatched = gaps.iter().any(|gap| {
            directory_to_retry(gap).is_none_or(|directory| !uncovered.contains(directory))
        });
        if let Some(first) = gaps.first() {
            crate::slog_warn!(
                "watcher could not watch {} path(s) under {}; first: {} ({:?})",
                gaps.len(),
                root.display(),
                first.path.display(),
                first.kind
            );
        }
        counters.bash_flush.set_marker_directory(
            if git_watched
                && std::fs::symlink_metadata(&git_directory).is_ok_and(|metadata| metadata.is_dir())
            {
                git_directory
            } else {
                root.clone()
            },
        );

        let watched_directory_count = Arc::new(AtomicUsize::new(watched_directories.len()));
        let thread_count = Arc::clone(&watched_directory_count);
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_shutdown = Arc::clone(&shutdown);
        let lifetime = thread_repair.lifetime();
        let mut exclusions = exclusions;
        let mut exclusion_paths = exclusion_paths;
        let mut exclusion_state = exclusion_state;
        let mut dropped_paths = watcher_exclusion_paths(&plan.dropped);
        let mut observed_generation = observed_generation;
        // Files found in directories that appeared after the watch was
        // set up, waiting to be reported. inotify watches each
        // directory on its own, and a new directory's watch is added
        // only after its create event arrives, so anything written
        // into it before then produces no event at all (a checkout or
        // a generator that creates a directory and fills it straight
        // away). Enumerating the directory once recovers those files.
        let mut new_directory_files = PendingNewDirectoryFiles::default();
        let uncovered = Uncovered::new(uncovered);
        let mut retry_uncovered = None;
        let mut pending_rebuild: Option<PendingWatchRebuild> = None;
        let mut rebuild_needed = false;
        let mut repair_retry = RepairRetry::default();
        let mut retained_before_loss = 0usize;
        let mut native_loss_after_request = None;

        let worker = workers::backend().map_err(notify::Error::io)?.submit(
            move || {
                let _keep_repair_alive = &lifetime;
                let repair = &thread_repair;
                for _ in 0..workers::EVENTS_PER_TURN {
                    if thread_shutdown.load(Ordering::Acquire) {
                        return Turn::Done;
                    }
                    if new_directory_files.due() {
                        if tx.send(Ok(new_directory_files.take_event())).is_err() {
                            return Turn::Done;
                        }
                    }
                    let generation = matcher_generation.load(Ordering::Acquire);
                    if pending_rebuild
                        .as_ref()
                        .is_some_and(|work| work.generation != generation)
                    {
                        // An old matcher's result must not restore its watch set.
                        if let Some(cancel) = pending_rebuild
                            .as_ref()
                            .and_then(|work| work.cancel.as_ref())
                        {
                            // Keep the worker slot until cancellation takes
                            // effect, even if a directory read is still blocked.
                            cancel.store(true, Ordering::Release);
                        } else {
                            pending_rebuild = None;
                        }
                    }
                    if let Some(outcome) = pending_rebuild.as_ref().and_then(|work| work.poll()) {
                        let mut work = pending_rebuild
                            .take()
                            .expect("completed rebuild is pending");
                        if work.generation != generation {
                            continue;
                        }
                        match outcome {
                            Ok((desired, unread)) => {
                                // Create events can install replacement watches after the
                                // helper recorded the old inode. Keep those installations
                                // separate so the stale snapshot cannot evict them.
                                let concurrent_watches = std::mem::take(&mut work.installed);
                                let mut desired = desired_watch_directories(
                                    desired,
                                    &watched_directories,
                                    &matcher,
                                    &exclusion_paths,
                                    &root,
                                    work.repair_sequence.is_some(),
                                    &mut uncovered.borrow_mut(),
                                );
                                desired.extend(
                                    concurrent_watches
                                        .iter()
                                        .filter(|directory| {
                                            watched_directories.contains_key(*directory)
                                        })
                                        .cloned(),
                                );
                                {
                                    let mut uncovered = uncovered.borrow_mut();
                                    // A walk after a new watch knows better than
                                    // the helper what it could read.
                                    uncovered.extend(
                                        unread
                                            .into_iter()
                                            .filter(|path| !concurrent_watches.contains(path)),
                                    );
                                    // Forget those the rules leave out now, and
                                    // those whose removal was lost.
                                    uncovered.retain(|directory| {
                                        !matches!(DirectoryIdentity::look(directory), Ok(None))
                                            && !watcher_directory_is_ignored_by_matcher(
                                                &matcher, directory, &root,
                                            )
                                    });
                                }
                                let boundary = exclusion_state
                                    .boundary()
                                    .filter(|_| work.repair_sequence.is_some());
                                if let Err(error) = reconcile_watch_directories(
                                    &root,
                                    &mut watched_directories,
                                    desired,
                                    &concurrent_watches,
                                    &uncovered,
                                    boundary.map(|boundary| {
                                        (boundary, &matcher, exclusion_paths.as_slice())
                                    }),
                                    |directory, install| {
                                        if install {
                                            let result = watch_directory(
                                                &mut watcher,
                                                directory,
                                                &mut watch,
                                                &counters,
                                            );
                                            skip_refused_directory(
                                                result, directory, &root, &uncovered, &counters,
                                                &tx,
                                            )
                                        } else {
                                            let _ = watcher.unwatch(directory);
                                            Ok(false)
                                        }
                                    },
                                ) {
                                    let _ = tx.send(Err(error));
                                    return Turn::Done;
                                }
                                thread_count.store(watched_directories.len(), Ordering::Release);
                                rebuild_needed = false;
                                // Files in the folders watched from here on may
                                // have changed unreported until now.
                                counters.note_reporting_break();
                                let covered = uncovered.borrow().is_empty();
                                counters.set_reporting_incomplete(unwatched || !covered);
                                if !covered {
                                    // Their new permissions can be older than this
                                    // rebuild, so do not wait for an event.
                                    let mut event = Event::new(EventKind::Modify(
                                        ModifyKind::Metadata(MetadataKind::Any),
                                    ));
                                    event.paths = uncovered.borrow().iter().cloned().collect();
                                    retry_uncovered = Some(event);
                                }
                                if let Some(sequence) = work.repair_sequence {
                                    // A loss during the walk needs a new walk; acknowledge
                                    // only what was pending when this walk started.
                                    repair.acknowledge(sequence);
                                    repair_retry = RepairRetry::default();
                                }
                            }
                            Err(reason) => {
                                if work.repair_sequence.is_some() {
                                    repair_retry.failed(Instant::now());
                                }
                                if work.from_plan {
                                    planning.walk_unavailable(&root, generation, &counters, reason);
                                }
                            }
                        }
                    }
                    let mut attempted = false;
                    let update = if pending_rebuild.is_none() {
                        planning.replacement(
                            &root,
                            generation,
                            &counters,
                            &mut exclusion_state,
                            &matcher,
                            || {
                                attempted = true;
                                derive(&root, &matcher)
                            },
                        )
                    } else {
                        None
                    };
                    if let Some(update) = update {
                        let replacement_paths = exclusion_state.paths();
                        let replacement_exclusions = match update {
                            crate::watcher_filter::WatcherExclusionUpdate::Planned(plan) => {
                                dropped_paths = watcher_exclusion_paths(&plan.dropped);
                                plan.selected
                            }
                            crate::watcher_filter::WatcherExclusionUpdate::Reduced => exclusions
                                .iter()
                                .filter(|entry| {
                                    replacement_paths.iter().any(|path| path == entry.path())
                                })
                                .cloned()
                                .collect(),
                        };
                        forget_removed_watch_paths(
                            &mut watched_directories,
                            &replacement_paths,
                            |directory| {
                                let _ = watcher.unwatch(directory);
                            },
                        );
                        thread_count.store(watched_directories.len(), Ordering::Release);
                        rebuild_needed = true;
                        counters.set_reporting_incomplete(true);
                        observed_generation = Some(generation);

                        counters.set_backend_exclusions(
                            observed_generation.unwrap_or(0),
                            replacement_paths.clone(),
                            dropped_paths.clone(),
                        );
                        if replacement_exclusions != exclusions {
                            super::log_exclusions(&root, &replacement_exclusions, generation);
                            exclusions = replacement_exclusions;
                        }
                        exclusion_paths = replacement_paths;
                    }
                    let pending_repair = repair.pending();
                    let repair_sequence = pending_repair
                        .filter(|_| {
                            retained_before_loss == 0
                                && repair_retry
                                    .at
                                    .is_none_or(|deadline| Instant::now() >= deadline)
                        })
                        .filter(|sequence| {
                            native_loss_after_request.is_none_or(|previous| *sequence > previous)
                        });
                    // A loss may cause the drain to replace the matcher. Wait
                    // for its repair request rather than starting a plan-only
                    // walk in the interval between publication and request.
                    let from_plan = attempted
                        && rebuild_needed
                        && ((native_loss_after_request.is_none() && pending_repair.is_none())
                            || repair_sequence.is_some());
                    if pending_rebuild.is_none() && (repair_sequence.is_some() || from_plan) {
                        if matcher_generation.load(Ordering::Acquire) != generation {
                            continue;
                        }
                        #[cfg(test)]
                        if let Some(sender) = repair_started.as_ref() {
                            let _ = sender.send(watched_directories.keys().cloned().collect());
                        }
                        let boundary = exclusion_state.boundary().cloned();
                        let walk_matcher = matcher.clone();
                        let walk_exclusions = exclusion_paths.clone();
                        let cancel = repair_sequence
                            .is_some()
                            .then(|| Arc::new(AtomicBool::new(false)));
                        let walk_cancel = cancel.clone();
                        let walk = move || {
                            boundary.map_or_else(WatchWalk::default, |boundary| {
                                collect_watch_directories_until(
                                    &boundary,
                                    &walk_matcher,
                                    &walk_exclusions,
                                    || {
                                        walk_cancel
                                            .as_ref()
                                            .is_some_and(|flag| flag.load(Ordering::Acquire))
                                    },
                                )
                            })
                        };
                        let result = if repair_sequence.is_some() {
                            start_mandatory_watch_repair(walk)
                        } else {
                            start_watcher_rebuild(walk)
                        };
                        match result {
                            Ok(result) => {
                                if repair_sequence.is_some() {
                                    native_loss_after_request = None;
                                }
                                pending_rebuild = Some(PendingWatchRebuild {
                                    generation,
                                    result,
                                    installed: BTreeSet::new(),
                                    repair_sequence,
                                    from_plan,
                                    cancel,
                                })
                            }
                            Err(reason) => {
                                if repair_sequence.is_some() {
                                    repair_retry.failed(Instant::now());
                                }
                                if from_plan {
                                    planning.walk_unavailable(&root, generation, &counters, reason);
                                }
                            }
                        }
                    }

                    #[cfg(any(test, feature = "test-support"))]
                    super::activity_tests::note_backend_wait(&counters);
                    let deadline =
                        if pending_rebuild.is_some() || new_directory_files.since.is_some() {
                            // Keep polling only while a rebuild or deferred report needs it.
                            Some(Instant::now() + PENDING_WORK_POLL_INTERVAL)
                        } else {
                            planning
                                .retry_deadline()
                                .into_iter()
                                .chain(repair_retry.at)
                                .min()
                        };
                    let after_rebuild = retry_uncovered.is_some();
                    let message = if let Some(event) = retry_uncovered.take() {
                        Ok(Message::Events(Ok(event)))
                    } else {
                        let message = if retained_before_loss == 0 {
                            backend_rx.receive(Some(Instant::now()))
                        } else {
                            backend_rx.receive_retained(Some(Instant::now()))
                        };
                        if matches!(message, Ok(Message::Events(_))) {
                            retained_before_loss = retained_before_loss.saturating_sub(1);
                        }
                        message
                    };
                    match message {
                        Ok(Message::Events(Ok(event))) => {
                            if event.need_rescan() {
                                native_loss_after_request = Some(repair.pending().unwrap_or(0));
                                repair.note_loss(
                                    crate::watcher_filter::RescanReason::from_event_info(
                                        event.info(),
                                    ),
                                );
                            }
                            let had_uncovered = !uncovered.borrow().is_empty();
                            // inotify does not say which attribute changed. A
                            // parent's permissions count for everything below it.
                            let retries =
                                if matches!(event.kind, EventKind::Modify(ModifyKind::Metadata(_)))
                                {
                                    at_or_below(&uncovered.borrow(), &event.paths)
                                } else {
                                    Vec::new()
                                };
                            let directory_arrival = is_directory_arrival(&event);
                            if event.paths.iter().any(|path| {
                                super::cookie::is_cookie_path(path)
                                    || (counters.bash_changes.get().is_some()
                                        && super::flush::is_marker_path(path))
                            }) {
                                // New-directory recovery waits briefly for duplicate kernel
                                // events. Publish its files before the ordered marker too.
                                if !new_directory_files.files.is_empty()
                                    && tx.send(Ok(new_directory_files.take_event())).is_err()
                                {
                                    return Turn::Done;
                                }
                            }
                            let changed_paths = exclusion_state.refresh_event(&event);
                            if !changed_paths.is_empty() {
                                exclusion_paths = exclusion_state.paths();
                                counters.set_backend_exclusions(
                                    observed_generation.unwrap_or(0),
                                    exclusion_paths.clone(),
                                    dropped_paths.clone(),
                                );
                                forget_removed_watch_paths(
                                    &mut watched_directories,
                                    &exclusion_paths,
                                    |directory| {
                                        let _ = watcher.unwatch(directory);
                                    },
                                );
                            }
                            if matches!(
                                event.kind,
                                EventKind::Remove(_)
                                    | EventKind::Modify(ModifyKind::Name(
                                        RenameMode::From | RenameMode::Both
                                    ))
                            ) {
                                let removed = if matches!(
                                    event.kind,
                                    EventKind::Modify(ModifyKind::Name(RenameMode::Both))
                                ) {
                                    &event.paths[..event.paths.len().min(1)]
                                } else {
                                    &event.paths[..]
                                };
                                forget_removed_watch_paths(
                                    &mut watched_directories,
                                    removed,
                                    |directory| {
                                        let _ = watcher.unwatch(directory);
                                    },
                                );
                                let gone = at_or_below(&uncovered.borrow(), removed);
                                for directory in gone {
                                    uncovered.borrow_mut().remove(&directory);
                                }
                                thread_count.store(watched_directories.len(), Ordering::Release);
                            }
                            let mut scan_paths = new_tree_event_paths(&event, &changed_paths);
                            let new_trees = !scan_paths.is_empty();
                            scan_paths.extend(retries.iter().cloned());
                            let mut scan = NewDirectoryScan::Complete;
                            if let Some(boundary) = exclusion_state
                                .boundary()
                                .filter(|_| !scan_paths.is_empty())
                            {
                                let deadline = Instant::now() + NEW_DIRECTORY_SCAN_BUDGET;
                                for path in &scan_paths {
                                    match watch_new_tree(
                                        path,
                                        boundary,
                                        &matcher,
                                        &exclusion_paths,
                                        &mut watched_directories,
                                        &uncovered,
                                        Some(FileReport {
                                            pending: &mut new_directory_files,
                                            cap: NEW_DIRECTORY_FILE_CAP,
                                            deadline,
                                        }),
                                        |directory| {
                                            let result = watch_directory(
                                                &mut watcher,
                                                directory,
                                                &mut watch,
                                                &counters,
                                            );
                                            let installed = skip_refused_directory(
                                                result, directory, &root, &uncovered, &counters,
                                                &tx,
                                            )?;
                                            if installed {
                                                if let Some(work) = pending_rebuild.as_mut() {
                                                    work.installed.insert(directory.to_path_buf());
                                                }
                                            }
                                            Ok(installed)
                                        },
                                    ) {
                                        Ok(NewDirectoryScan::Complete) => {}
                                        Ok(NewDirectoryScan::Bounded) => {
                                            scan = NewDirectoryScan::Bounded;
                                        }
                                        Err(error) => {
                                            let _ = tx.send(Err(error));
                                            return Turn::Done;
                                        }
                                    }
                                }
                                thread_count.store(watched_directories.len(), Ordering::Release);
                                new_directory_files.forget_uncovered(&uncovered.borrow());
                            }
                            // The filter can answer an arrival with a rescan, and a
                            // rescan starts the next rebuild. So report only the
                            // retried directories that are covered now, and not the
                            // ones below another one of them.
                            let mut recovered = retries;
                            recovered.retain(|path| !uncovered.borrow().contains(path));
                            recovered.dedup_by(|path, above| path.starts_with(above));
                            if scan == NewDirectoryScan::Bounded
                                && (new_trees || !recovered.is_empty())
                            {
                                // Too many files or too slow: ask for a
                                // rescan rather than report part of them.
                                let rescan = Event::new(EventKind::Other).set_flag(Flag::Rescan);
                                if tx.send(Ok(rescan)).is_err() {
                                    return Turn::Done;
                                }
                            }
                            // A rebuild that is still needed completes the reports itself.
                            if !uncovered.borrow().is_empty() {
                                counters.set_reporting_incomplete(true);
                            } else if had_uncovered && !rebuild_needed {
                                counters.note_reporting_break();
                                counters.set_reporting_incomplete(unwatched);
                            }
                            if !recovered.is_empty() {
                                let mut arrival = Event::new(event.kind)
                                    .set_info(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO);
                                arrival.paths = recovered;
                                if tx.send(Ok(arrival)).is_err() {
                                    return Turn::Done;
                                }
                            }
                            if after_rebuild {
                                continue; // The system did not send this event.
                            }
                            // The kernel reports this path itself, so the
                            // enumeration need not.
                            new_directory_files.forget(&event.paths);
                            // Files found during watch registration must still arrive
                            // before cookie acknowledgments. Tag directories too so
                            // bounded recovery and pending reporting match other platforms.
                            let event = if directory_arrival {
                                event.set_info(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO)
                            } else {
                                event
                            };
                            if tx.send(Ok(event)).is_err() {
                                return Turn::Done;
                            }
                        }
                        Ok(Message::Events(Err(error))) => {
                            if tx.send(Err(error)).is_err() {
                                return Turn::Done;
                            }
                        }
                        Ok(Message::Failed(error)) => {
                            repair.note_loss(crate::watcher_filter::RescanReason::Unknown);
                            tx.send_terminal_error(error);
                            return Turn::Done;
                        }
                        Ok(Message::Loss) => {
                            // Report loss immediately, but apply the finite queue
                            // prefix before walking. Otherwise a queued removal
                            // can undo a replacement watch installed by the repair.
                            retained_before_loss = backend_rx.retained_len();
                            native_loss_after_request = Some(repair.pending().unwrap_or(0));
                            repair
                                .note_loss(crate::watcher_filter::RescanReason::NativeMailboxFull);
                            if tx.send(Ok(mailbox::loss_event())).is_err() {
                                return Turn::Done;
                            }
                        }
                        Ok(Message::Wake) => {}
                        Err(mpsc::RecvTimeoutError::Timeout) => return Turn::Park(deadline),
                        Err(mpsc::RecvTimeoutError::Disconnected) => return Turn::Done,
                    }
                }
                Turn::Ready
            },
            |worker| wake.connect(worker),
        );

        Ok(Self {
            shutdown,
            wake,
            repair,
            worker,
            watched_directory_count,
            #[cfg(test)]
            native_sender,
        })
    }

    #[doc(hidden)]
    pub fn install_watch_repair_slot(&self, slot: &WatchRepairSlot) {
        slot.install(&self.repair, &self.wake);
    }

    #[cfg(test)]
    fn request_watch_repair(&self) -> super::watch_repair::WatchRepair {
        let slot = WatchRepairSlot::default();
        self.install_watch_repair_slot(&slot);
        slot.request_watch_repair()
    }

    #[cfg(test)]
    fn watched_directory_count(&self) -> usize {
        self.watched_directory_count.load(Ordering::Acquire)
    }
}

struct PendingWatchRebuild {
    generation: u64,
    result: mpsc::Receiver<Result<WatchWalk, ExclusionPlanUnavailable>>,
    installed: BTreeSet<PathBuf>,
    repair_sequence: Option<u64>,
    from_plan: bool,
    cancel: Option<Arc<AtomicBool>>,
}

impl Drop for PendingWatchRebuild {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Release);
        }
    }
}

fn start_mandatory_watch_repair(
    walk: impl FnOnce() -> WatchWalk + Send + 'static,
) -> Result<mpsc::Receiver<Result<WatchWalk, ExclusionPlanUnavailable>>, ExclusionPlanUnavailable> {
    let (result, receive) = mpsc::channel();
    // Coverage recovery must finish even when a listing takes too long for
    // the pool shared by optional exclusion walks. Start a dedicated worker.
    let _worker = thread::Builder::new()
        .name("aft-inotify-repair".to_string())
        .spawn(move || {
            let _ = result.send(Ok(walk()));
        })
        .map_err(|_| ExclusionPlanUnavailable::SpawnFailed)?;
    Ok(receive)
}

#[derive(Default)]
struct RepairRetry {
    failures: u32,
    at: Option<Instant>,
}

impl RepairRetry {
    fn failed(&mut self, now: Instant) {
        let delay = REPAIR_RETRY_DELAY
            .saturating_mul(1 << self.failures.min(16))
            .min(REPAIR_RETRY_MAX);
        self.failures = self.failures.saturating_add(1);
        self.at = Some(now + delay);
    }
}

impl PendingWatchRebuild {
    fn poll(&self) -> Option<Result<WatchWalk, ExclusionPlanUnavailable>> {
        match self.result.try_recv() {
            Ok(result) => Some(result),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => {
                Some(Err(ExclusionPlanUnavailable::WorkerDisconnected))
            }
        }
    }
}

impl Drop for ProjectWatcher {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.wake.signal();
        self.watched_directory_count.store(0, Ordering::Release);
        self.worker.wait();
    }
}

// A removed directory cannot contain live files to invalidate. A move out
// produces a rename event for its old path; a move into the root is scanned
// on Rename(To), including any files already present in its subtree.
fn fatal_watch_error(error: &notify::Error) -> bool {
    matches!(error.kind, ErrorKind::MaxFilesWatch)
        || matches!(&error.kind, ErrorKind::Io(io) if matches!(io.raw_os_error(), Some(libc::ENOSPC | libc::EMFILE | libc::ENFILE)))
}

fn watch_directory<F>(
    watcher: &mut NativeWatcher,
    path: &Path,
    watch: &mut F,
    counters: &crate::watcher_backend::counters::WatcherCounters,
) -> notify::Result<bool>
where
    F: FnMut(&mut NativeWatcher, &Path) -> notify::Result<()>,
{
    match watch(watcher, path) {
        Ok(()) => Ok(true),
        Err(error) => {
            // Limits and resource exhaustion are failures of the watcher, even
            // if the directory happens to disappear before the recheck.
            let fatal = fatal_watch_error(&error);
            if !fatal
                && (matches!(error.kind, ErrorKind::PathNotFound)
                    || matches!(&error.kind, ErrorKind::Io(io) if io.kind() == std::io::ErrorKind::NotFound)
                    || matches!(std::fs::metadata(path), Err(io) if io.kind() == std::io::ErrorKind::NotFound))
            {
                counters.note_watch_lost_race();
                Ok(false)
            } else {
                Err(error)
            }
        }
    }
}

/// Directories whose tree the watches do not fully cover: the system refused
/// the watch, the listing, or a look at the children. The root can be one. One
/// leaves the set when [`watch_new_tree`] has watched and listed it, or when it
/// is gone. A child that cannot be looked at puts its parent back.
type Uncovered = RefCell<BTreeSet<PathBuf>>;

/// The directory to walk again to close `gap`, when that can help. A parent's
/// watch reports when its permissions change or it goes away.
fn directory_to_retry(gap: &super::CoverageGap) -> Option<&Path> {
    use super::CoverageGapKind::{ListingFailed, MetadataFailed, WatchFailed, WatchLost};
    match gap.kind {
        WatchLost
        | ListingFailed(std::io::ErrorKind::NotFound)
        | MetadataFailed(std::io::ErrorKind::NotFound)
        | ListingFailed(std::io::ErrorKind::PermissionDenied)
        | WatchFailed(std::io::ErrorKind::PermissionDenied) => Some(&gap.path),
        MetadataFailed(std::io::ErrorKind::PermissionDenied) => gap.path.parent(),
        _ => None,
    }
}

/// The members of `set` that are one of `paths` or below one.
fn at_or_below(set: &BTreeSet<PathBuf>, paths: &[PathBuf]) -> Vec<PathBuf> {
    // Paths sort by component, so a directory's descendants follow it.
    paths
        .iter()
        .flat_map(|path| {
            set.range(path.clone()..)
                .take_while(move |member| member.starts_with(path))
        })
        .cloned()
        .collect()
}

/// Keeps the other watches when the system refuses one directory below `root`.
/// The filter hears of the refusal only when `directory` is new in `uncovered`.
fn skip_refused_directory(
    result: notify::Result<bool>,
    directory: &Path,
    root: &Path,
    uncovered: &Uncovered,
    counters: &crate::watcher_backend::counters::WatcherCounters,
    tx: &crate::watcher_filter::RawEventSender,
) -> notify::Result<bool> {
    // `notify` can accept a watch and then fail to look at the directory. That
    // error has no path.
    let result = result.map_err(|error| {
        if error.paths.is_empty() {
            error.add_path(directory.to_path_buf())
        } else {
            error
        }
    });
    match result {
        Err(error) if watch_error::is_local(&error, root) => {
            if uncovered.borrow_mut().insert(directory.to_path_buf()) {
                counters.set_reporting_incomplete(true);
                tx.send(Err(error))
                    .map_err(|_| notify::Error::generic("watcher channel disconnected"))?;
            }
            Ok(false)
        }
        result => result,
    }
}

/// Outcome of enumerating newly watched directories.
#[derive(Debug, PartialEq, Eq)]
enum NewDirectoryScan {
    /// Every file was found and queued.
    Complete,
    /// The file cap or the time budget stopped the walk; the caller asks for
    /// a rescan instead.
    Bounded,
}

/// Files found by enumerating directories that appeared after the watch was
/// set up, held briefly so a kernel event for the same path replaces them.
#[derive(Default)]
struct PendingNewDirectoryFiles {
    files: BTreeSet<PathBuf>,
    since: Option<Instant>,
}

impl PendingNewDirectoryFiles {
    fn queue(&mut self, path: PathBuf) {
        if self.files.insert(path) && self.since.is_none() {
            self.since = Some(Instant::now());
        }
    }

    /// Drop paths the kernel reported itself.
    fn forget(&mut self, paths: &[PathBuf]) {
        for path in paths {
            self.files.remove(path);
        }
        if self.files.is_empty() {
            self.since = None;
        }
    }

    /// Drop the files of directories in `uncovered`. The walk that covers such
    /// a directory reports them. An ignore file reported before that starts a
    /// rebuild, which walks the directory again without end.
    fn forget_uncovered(&mut self, uncovered: &BTreeSet<PathBuf>) {
        self.files
            .retain(|file| !file.parent().is_some_and(|dir| uncovered.contains(dir)));
        if self.files.is_empty() {
            self.since = None;
        }
    }

    fn due(&self) -> bool {
        self.since
            .is_some_and(|since| since.elapsed() >= NEW_DIRECTORY_REPORT_DELAY)
    }

    /// One create event naming every queued file.
    fn take_event(&mut self) -> Event {
        self.since = None;
        let mut event = Event::new(EventKind::Create(CreateKind::File));
        for path in std::mem::take(&mut self.files) {
            event = event.add_path(path);
        }
        event
    }
}

fn is_directory_arrival(event: &Event) -> bool {
    // Marker folders are acknowledgments, never trees to watch and walk.
    if event
        .paths
        .iter()
        .any(|path| crate::watcher_markers::is_marker_path(path))
    {
        return false;
    }
    match event.kind {
        EventKind::Create(CreateKind::Folder) => true,
        EventKind::Modify(ModifyKind::Name(mode)) if mode != RenameMode::From => {
            // A paired rename names the source first and the destination last.
            // Inspecting the source could misclassify an ordinary file rename
            // if that old name has already been reused for a directory.
            event.paths.last().is_some_and(|path| {
                std::fs::symlink_metadata(path)
                    .is_ok_and(|metadata| metadata.is_dir() && !metadata.file_type().is_symlink())
            })
        }
        _ => false,
    }
}

fn new_tree_event_paths(event: &Event, changed_external_paths: &[PathBuf]) -> BTreeSet<PathBuf> {
    let mut paths: BTreeSet<_> = changed_external_paths.iter().cloned().collect();
    // Only directory creates and untyped renames can introduce a local tree.
    // A remove needs a scan only when an external boundary changed: the old
    // link may already have been replaced before its remove event is handled.
    if matches!(
        event.kind,
        EventKind::Create(CreateKind::Folder) | EventKind::Modify(ModifyKind::Name(_))
    ) {
        paths.extend(event.paths.iter().cloned());
    }
    paths.retain(|path| !crate::watcher_markers::is_marker_path(path));
    paths
}

/// Watches `root` and every directory under it that is not watched yet, and
/// queues the non-ignored files found in them.
///
struct FileReport<'a> {
    pending: &'a mut PendingNewDirectoryFiles,
    cap: usize,
    deadline: Instant,
}

/// Each directory's watch is installed before the directory is read. Then a
/// child created after the read is reported by the kernel, and one created
/// before it is found by the read, so nothing falls between the two. Reading
/// first leaves a gap: a subdirectory created after the read but before its
/// parent's watch was installed would never be watched at all.
///
/// Every new directory is still watched. File listing stops at `cap` files or
/// at `deadline`, and the result is then `Bounded` so the caller can ask for a
/// rescan instead of reporting a partial list.
#[allow(clippy::too_many_arguments)]
fn watch_new_tree(
    root: &Path,
    boundary: &crate::watcher_filter::WatcherWalkBoundary,
    matcher: &SharedGitignore,
    exclusions: &[PathBuf],
    watched: &mut DirectoryWatches,
    uncovered: &Uncovered,
    mut files: Option<FileReport<'_>>,
    mut watch: impl FnMut(&Path) -> notify::Result<bool>,
) -> notify::Result<NewDirectoryScan> {
    let project_root = boundary.root();
    let excluded = |path: &Path, is_dir| {
        exclusions.iter().any(|excluded| path.starts_with(excluded))
            || if is_dir {
                watcher_directory_is_ignored_by_matcher(matcher, path, project_root)
            } else {
                watcher_path_is_ignored_by_matcher(matcher, path, project_root)
            }
    };
    let mut stack = vec![(root.to_path_buf(), false)];
    let mut found = 0usize;
    let mut scan = NewDirectoryScan::Complete;
    while let Some((directory, below_retried)) = stack.pop() {
        if crate::watcher_markers::is_marker_path(&directory) {
            continue;
        }
        if excluded(&directory, true) {
            continue;
        }
        // The boundary check comes first: it does not tell why it refuses, but
        // the lookup after it does when a parent is closed.
        let allowed = boundary.allows_directory(&directory);
        let identity = match DirectoryIdentity::look(&directory) {
            Ok(Some(identity)) if allowed => identity,
            Ok(Some(_)) => continue,
            Ok(None) => {
                uncovered.borrow_mut().remove(&directory);
                continue;
            }
            Err(error) => {
                let mut uncovered = uncovered.borrow_mut();
                note_closed_parent(&directory, project_root, &error, &mut uncovered);
                continue;
            }
        };
        // While a directory was on the list, a watched one below it can have got
        // a child that nobody saw. So a retry walks the full tree.
        let retried = below_retried || uncovered.borrow().contains(&directory);
        let unchanged = watched.get(&directory) == Some(&identity);
        if unchanged && !retried {
            continue;
        }
        install_watch(&directory, identity, watched, &mut watch)?;
        if !watched.contains_key(&directory) {
            continue;
        }
        let Some(entries) = list_directory(&directory, &mut uncovered.borrow_mut()) else {
            continue;
        };
        for entry in entries {
            let Some(entry) = read_entry(&directory, entry, &mut uncovered.borrow_mut()) else {
                continue;
            };
            let path = entry.path();
            let kind = entry.file_type();
            if entry_is_directory(&directory, kind, &mut uncovered.borrow_mut()) {
                stack.push((path, retried));
                continue;
            }
            // The watch has already reported the files of an unchanged directory.
            let Some(files) = files.as_mut().filter(|_| !unchanged) else {
                continue;
            };
            if scan == NewDirectoryScan::Bounded {
                continue;
            }
            if found >= files.cap || Instant::now() >= files.deadline {
                scan = NewDirectoryScan::Bounded;
                continue;
            }
            if excluded(&path, false) {
                continue;
            }
            found += 1;
            files.pending.queue(path);
        }
    }
    Ok(scan)
}

/// Lists `directory` and keeps in `uncovered` whether that was possible.
fn list_directory(directory: &Path, uncovered: &mut BTreeSet<PathBuf>) -> Option<std::fs::ReadDir> {
    match crate::watcher_filter::exclusion_read_dir(directory) {
        Ok(entries) => {
            uncovered.remove(directory);
            Some(entries)
        }
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                uncovered.insert(directory.to_path_buf());
            }
            None
        }
    }
}

/// The next entry of `directory`. A listing that fails after the folder was
/// opened can miss a folder that has no watch, so `directory` goes in
/// `uncovered`.
fn read_entry<T>(
    directory: &Path,
    entry: std::io::Result<T>,
    uncovered: &mut BTreeSet<PathBuf>,
) -> Option<T> {
    match entry {
        Ok(entry) => Some(entry),
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                uncovered.insert(directory.to_path_buf());
            }
            None
        }
    }
}

/// Whether an entry of `directory` with this type is a directory. Some
/// filesystems need search permission to tell the type. Without it the entry can
/// be a directory that has no watch, so `directory` goes in `uncovered`.
fn entry_is_directory(
    directory: &Path,
    kind: std::io::Result<std::fs::FileType>,
    uncovered: &mut BTreeSet<PathBuf>,
) -> bool {
    match kind {
        Ok(kind) => kind.is_dir(),
        Err(error) => {
            if error.kind() == std::io::ErrorKind::PermissionDenied {
                uncovered.insert(directory.to_path_buf());
            }
            false
        }
    }
}

/// Puts the parent of `directory` in `uncovered` when `error` says that the
/// parent does not let us look at `directory`. Take the error of the lookup that
/// made the caller skip `directory`: the parent can be open again by now.
fn note_closed_parent(
    directory: &Path,
    root: &Path,
    error: &std::io::Error,
    uncovered: &mut BTreeSet<PathBuf>,
) {
    if directory != root && error.kind() == std::io::ErrorKind::PermissionDenied {
        uncovered.extend(directory.parent().map(Path::to_path_buf));
    }
}

/// Drops the watches at and below `paths`, calling `unwatch` for each once, in
/// path order. A deleted file is one of `paths` too and usually has none, so
/// only the watches below a path are looked at, never all of them.
fn forget_removed_watch_paths(
    watched: &mut DirectoryWatches,
    paths: &[PathBuf],
    mut unwatch: impl FnMut(&Path),
) {
    // Paths sort by component, so a directory's descendants follow it.
    let removed = paths
        .iter()
        .flat_map(|path| {
            watched
                .range(path.clone()..)
                .map(|(directory, _)| directory)
                .inspect(|_| {
                    #[cfg(test)]
                    tests::WATCHES_VISITED.with(|count| count.set(count.get() + 1));
                })
                .take_while(move |directory| directory.starts_with(path))
        })
        .cloned()
        .collect::<BTreeSet<_>>();
    for directory in removed {
        unwatch(&directory);
        watched.remove(&directory);
    }
}

fn install_watch(
    directory: &Path,
    identity: DirectoryIdentity,
    watched: &mut DirectoryWatches,
    mut watch: impl FnMut(&Path) -> notify::Result<bool>,
) -> notify::Result<()> {
    watched.remove(directory);
    if watch(directory)? {
        watched.insert(directory.to_path_buf(), identity);
    }
    Ok(())
}

fn reconcile_watch_directories(
    root: &Path,
    watched: &mut DirectoryWatches,
    mut desired: BTreeSet<PathBuf>,
    concurrent: &BTreeSet<PathBuf>,
    uncovered: &Uncovered,
    repair: Option<(
        &crate::watcher_filter::WatcherWalkBoundary,
        &SharedGitignore,
        &[PathBuf],
    )>,
    mut update: impl FnMut(&Path, bool) -> notify::Result<bool>,
) -> notify::Result<()> {
    watched.retain(|path, _| {
        if desired.contains(path) {
            true
        } else {
            let _ = update(path, false);
            false
        }
    });
    while let Some(directory) = desired.pop_first() {
        // A watch installed while the helper was walking already used the
        // arm-then-list order. Do not follow a replacement path to re-arm it.
        if concurrent.contains(&directory) && watched.contains_key(&directory) {
            continue;
        }
        // A replaced parent invalidates its children's paths. A changed
        // entry in the same parent does not invalidate its watch.
        if let Some(parent) = directory.parent().filter(|_| directory != root) {
            match DirectoryIdentity::look(parent) {
                Ok(Some(current))
                    if watched
                        .get(parent)
                        .is_some_and(|installed| installed.same_inode(&current)) => {}
                Ok(_) => continue,
                // A directory above can have closed since the parent's turn.
                Err(error) => {
                    note_closed_parent(parent, root, &error, &mut uncovered.borrow_mut());
                    continue;
                }
            }
        }
        let identity = match DirectoryIdentity::look(&directory) {
            Ok(Some(identity)) => identity,
            looked => {
                if let Err(error) = looked {
                    note_closed_parent(&directory, root, &error, &mut uncovered.borrow_mut());
                }
                watched.remove(&directory);
                continue;
            }
        };
        let changed = watched.get(&directory) != Some(&identity);
        if let Some((boundary, matcher, exclusions)) = repair.filter(|_| changed) {
            // The helper listed this subtree before its watch was armed. Find
            // late children, but leave all file reporting to the content scan.
            watch_new_tree(
                &directory,
                boundary,
                matcher,
                exclusions,
                watched,
                uncovered,
                None,
                |directory| {
                    let armed = update(directory, true)?;
                    if armed {
                        // The subtree walk has already armed this directory.
                        desired.remove(directory);
                    }
                    Ok(armed)
                },
            )?;
        } else {
            install_watch(&directory, identity, watched, |directory| {
                update(directory, true)
            })?;
        }
    }
    Ok(())
}

type DirectoryWatches = BTreeMap<PathBuf, DirectoryIdentity>;

/// The directories a rebuild found, and those of them it could not read.
type WatchWalk = (DirectoryWatches, BTreeSet<PathBuf>);

#[derive(Debug, PartialEq, Eq)]
struct DirectoryIdentity {
    device: u64,
    inode: u64,
    change_time: (i64, i64),
}

impl DirectoryIdentity {
    /// `None` when `path` is gone or is not a directory.
    fn look(path: &Path) -> std::io::Result<Option<Self>> {
        use std::io::ErrorKind::{NotADirectory, NotFound};
        match std::fs::symlink_metadata(path) {
            Ok(metadata) => Ok(metadata.is_dir().then(|| Self::from_metadata(&metadata))),
            Err(error) if matches!(error.kind(), NotFound | NotADirectory) => Ok(None),
            Err(error) => Err(error),
        }
    }

    #[cfg(test)]
    fn read(path: &Path) -> Option<Self> {
        Self::look(path).ok().flatten()
    }

    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            change_time: (metadata.ctime(), metadata.ctime_nsec()),
        }
    }

    fn same_inode(&self, other: &Self) -> bool {
        self.device == other.device && self.inode == other.inode
    }
}

struct InitialRegistration {
    watched: DirectoryWatches,
    gaps: Vec<super::CoverageGap>,
}

/// Arm each parent before listing it. Keep covered directories running when a
/// descendant fails, but retain every gap so indexing cannot trust full coverage.
fn register_initial_tree(
    boundary: &crate::watcher_filter::WatcherWalkBoundary,
    matcher: &SharedGitignore,
    exclusions: &[PathBuf],
    watch: &mut dyn FnMut(&Path) -> notify::Result<bool>,
) -> notify::Result<InitialRegistration> {
    let root = boundary.root();
    let mut stack = vec![root.to_path_buf()];
    let mut installed = DirectoryWatches::new();
    let mut gaps = Vec::new();
    while let Some(directory) = stack.pop() {
        if directory != root && crate::watcher_markers::is_marker_path(&directory) {
            continue;
        }
        if exclusions
            .iter()
            .any(|excluded| directory.starts_with(excluded))
            || watcher_directory_is_ignored_by_matcher(matcher, &directory, root)
        {
            continue;
        }
        let metadata = match std::fs::symlink_metadata(&directory) {
            Ok(metadata) if metadata.is_dir() => metadata,
            Ok(_) => {
                gaps.push(super::CoverageGap {
                    path: directory,
                    kind: super::CoverageGapKind::WatchLost,
                });
                continue;
            }
            Err(error) if directory == root => {
                return Err(notify::Error::io(error).add_path(directory))
            }
            Err(error) => {
                gaps.push(super::CoverageGap {
                    path: directory,
                    kind: super::CoverageGapKind::MetadataFailed(error.kind()),
                });
                continue;
            }
        };
        if !boundary.allows_directory(&directory) {
            continue;
        }
        match watch(&directory) {
            Ok(true) => {}
            Ok(false) => {
                gaps.push(super::CoverageGap {
                    path: directory,
                    kind: super::CoverageGapKind::WatchLost,
                });
                continue;
            }
            Err(error) if directory == root || fatal_watch_error(&error) => return Err(error),
            Err(error) => {
                let kind = match &error.kind {
                    ErrorKind::Io(error) => error.kind(),
                    _ => std::io::ErrorKind::Other,
                };
                gaps.push(super::CoverageGap {
                    path: directory,
                    kind: super::CoverageGapKind::WatchFailed(kind),
                });
                continue;
            }
        }
        installed.insert(
            directory.clone(),
            DirectoryIdentity::from_metadata(&metadata),
        );
        #[cfg(test)]
        tests::block_watch_walk(&directory);
        #[cfg(test)]
        let entries = if tests::initial_listing_denied(&directory) {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        } else {
            crate::watcher_filter::exclusion_read_dir(&directory)
        };
        #[cfg(not(test))]
        let entries = crate::watcher_filter::exclusion_read_dir(&directory);
        match entries {
            Ok(entries) => {
                for entry in entries {
                    match entry {
                        Ok(entry) => match entry.file_type() {
                            Ok(kind) if kind.is_dir() => stack.push(entry.path()),
                            Ok(_) => {}
                            Err(error) => gaps.push(super::CoverageGap {
                                path: entry.path(),
                                kind: super::CoverageGapKind::MetadataFailed(error.kind()),
                            }),
                        },
                        Err(error) => gaps.push(super::CoverageGap {
                            path: directory.clone(),
                            kind: super::CoverageGapKind::ListingFailed(error.kind()),
                        }),
                    }
                }
            }
            Err(error) => gaps.push(super::CoverageGap {
                path: directory,
                kind: super::CoverageGapKind::ListingFailed(error.kind()),
            }),
        }
    }
    if !installed.contains_key(root) {
        return Err(notify::Error::path_not_found().add_path(root.to_path_buf()));
    }
    Ok(InitialRegistration {
        watched: installed,
        gaps,
    })
}

#[cfg(test)]
fn collect_watch_directories(
    boundary: &crate::watcher_filter::WatcherWalkBoundary,
    matcher: &SharedGitignore,
    exclusions: &[PathBuf],
) -> BTreeMap<PathBuf, DirectoryIdentity> {
    collect_watch_directories_until(boundary, matcher, exclusions, || false).0
}

fn collect_watch_directories_until(
    boundary: &crate::watcher_filter::WatcherWalkBoundary,
    matcher: &SharedGitignore,
    exclusions: &[PathBuf],
    cancelled: impl Fn() -> bool,
) -> WatchWalk {
    let root = boundary.root().to_path_buf();
    let mut directories = BTreeMap::new();
    let mut unread = BTreeSet::new();
    let mut stack = vec![root.clone()];

    while let Some(directory) = stack.pop() {
        if cancelled() {
            break;
        }
        if directory != root && crate::watcher_markers::is_marker_path(&directory) {
            continue;
        }
        if exclusions
            .iter()
            .any(|excluded| directory.starts_with(excluded))
            || watcher_directory_is_ignored_by_matcher(matcher, &directory, &root)
        {
            continue;
        }
        let allowed = boundary.allows_directory(&directory);
        let identity = match DirectoryIdentity::look(&directory) {
            Ok(Some(identity)) if allowed => identity,
            Ok(_) => continue,
            Err(error) => {
                note_closed_parent(&directory, &root, &error, &mut unread);
                continue;
            }
        };
        directories.insert(directory.clone(), identity);
        #[cfg(test)]
        tests::block_watch_walk(&directory);
        if cancelled() {
            break;
        }
        let Some(entries) = list_directory(&directory, &mut unread) else {
            continue;
        };
        for entry in entries {
            if cancelled() {
                return (directories, unread);
            }
            let Some(entry) = read_entry(&directory, entry, &mut unread) else {
                continue;
            };
            if entry_is_directory(&directory, entry.file_type(), &mut unread) {
                stack.push(entry.path());
            }
        }
    }
    (directories, unread)
}

fn desired_watch_directories(
    walked: BTreeMap<PathBuf, DirectoryIdentity>,
    watched: &DirectoryWatches,
    matcher: &SharedGitignore,
    exclusions: &[PathBuf],
    root: &Path,
    repairing: bool,
    uncovered: &mut BTreeSet<PathBuf>,
) -> BTreeSet<PathBuf> {
    let mut desired = BTreeSet::new();
    let mut stale = Vec::new();
    // Parents sort before descendants. Recheck each parent before lstat of its
    // children, since even lstat follows symlinks in ancestor components.
    for (directory, identity) in walked {
        let below_desired = directory == root
            || directory
                .parent()
                .is_some_and(|path| desired.contains(path));
        match below_desired.then(|| DirectoryIdentity::look(&directory)) {
            Some(Ok(Some(current))) if repairing || current.same_inode(&identity) => {
                desired.insert(directory);
            }
            looked => {
                // It is not gone when its parent has closed since the walk.
                if let Some(Err(error)) = looked {
                    note_closed_parent(&directory, root, &error, uncovered);
                }
                stale.push(directory);
            }
        }
    }
    // A previously watched path is not proof of a replacement's identity.
    // Watches installed during the walk are preserved separately on apply.
    desired.extend(
        watched
            .keys()
            .filter(|path| !stale.iter().any(|changed| path.starts_with(changed)))
            .cloned(),
    );
    desired.retain(|directory| {
        !crate::watcher_markers::is_marker_path(directory)
            && !exclusions.iter().any(|path| directory.starts_with(path))
            && !watcher_directory_is_ignored_by_matcher(matcher, directory, root)
    });
    desired
}

#[cfg(test)]
pub(super) mod tests {
    thread_local! {
        static INITIAL_LISTING_DENIED: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
        pub(super) static DROP_CREATE: std::cell::Cell<Option<PathBuf>> = const { std::cell::Cell::new(None) };
        pub(super) static ALLOW_NATIVE_PATH: std::cell::Cell<Option<PathBuf>> = const { std::cell::Cell::new(None) };
        pub(super) static REPAIR_STARTED: std::cell::Cell<Option<mpsc::Sender<BTreeSet<PathBuf>>>> = const { std::cell::Cell::new(None) };
    }

    pub(super) fn replace_create_with_overflow(
        event: notify::Result<Event>,
        path: Option<&Path>,
    ) -> notify::Result<Event> {
        event.map(|event| {
            if matches!(event.kind, EventKind::Create(CreateKind::Folder))
                && event
                    .paths
                    .iter()
                    .any(|created| Some(created.as_path()) == path)
            {
                Event::new(EventKind::Other).set_flag(Flag::Rescan)
            } else {
                event
            }
        })
    }
    pub(super) fn initial_listing_denied(path: &Path) -> bool {
        INITIAL_LISTING_DENIED.with(|denied| denied.borrow().as_deref() == Some(path))
    }
    struct InitialListingDenial(Option<PathBuf>);
    impl Drop for InitialListingDenial {
        fn drop(&mut self) {
            INITIAL_LISTING_DENIED.with(|denied| *denied.borrow_mut() = self.0.take());
        }
    }
    fn deny_initial_listing(path: PathBuf) -> InitialListingDenial {
        InitialListingDenial(INITIAL_LISTING_DENIED.with(|denied| denied.replace(Some(path))))
    }

    #[test]
    fn initial_subscription_arms_parent_before_listing_new_descendants() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let boundary = crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap();
        let mut order = Vec::new();
        let installed = register_initial_tree(
            &boundary,
            &Arc::new(RwLock::new(None)),
            &[],
            &mut |directory| {
                order.push(directory.to_path_buf());
                if directory == root {
                    std::fs::create_dir(root.join("during")).unwrap();
                }
                if directory == root.join("during") {
                    std::fs::create_dir(directory.join("nested")).unwrap();
                }
                Ok(true)
            },
        )
        .unwrap();
        assert_eq!(
            order,
            vec![
                root.clone(),
                root.join("during"),
                root.join("during/nested")
            ]
        );
        assert_eq!(installed.watched.len(), 3);
        assert!(installed.gaps.is_empty());
    }

    #[test]
    fn initial_subscription_reports_partial_watches_and_incomplete_listings() {
        for remove_after_watch in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            std::fs::create_dir(root.join("child")).unwrap();
            let boundary = crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap();
            let result = register_initial_tree(
                &boundary,
                &Arc::new(RwLock::new(None)),
                &[],
                &mut |directory| {
                    if directory == root {
                        return Ok(true);
                    }
                    if remove_after_watch {
                        std::fs::remove_dir(directory).unwrap();
                        Ok(true)
                    } else {
                        Ok(false)
                    }
                },
            );
            let registration = result.unwrap();
            assert!(registration.watched.contains_key(&root));
            assert!(registration
                .gaps
                .iter()
                .any(|gap| gap.path == root.join("child")));
        }
    }

    #[test]
    fn initial_subscription_reports_a_directory_it_could_not_list() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        std::fs::create_dir_all(root.join("locked/inner")).unwrap();
        let boundary = crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap();
        let _denied = deny_initial_listing(root.join("locked"));
        let registration =
            register_initial_tree(&boundary, &Arc::new(RwLock::new(None)), &[], &mut |_| {
                Ok(true)
            })
            .unwrap();
        // The directory itself is watched, but nothing under it could be
        // found, so the gap names it and its child stays unwatched.
        assert!(registration.watched.contains_key(&root.join("locked")));
        assert!(!registration
            .watched
            .contains_key(&root.join("locked/inner")));
        assert_eq!(
            registration.gaps,
            vec![super::super::CoverageGap {
                path: root.join("locked"),
                kind: super::super::CoverageGapKind::ListingFailed(
                    std::io::ErrorKind::PermissionDenied
                ),
            }]
        );
    }

    #[test]
    fn initial_subscription_cannot_certify_a_root_lost_before_registration() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let boundary = crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap();
        std::fs::remove_dir(&root).unwrap();
        let result =
            register_initial_tree(&boundary, &Arc::new(RwLock::new(None)), &[], &mut |_| {
                Ok(true)
            });
        assert!(result.is_err());
    }

    #[test]
    fn watcher_cookie_inotify_recovery_precedes_root_cookie_without_command_tracking() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let staging = tempfile::tempdir().unwrap();
        let tree = staging.path().join("tree");
        std::fs::create_dir(&tree).unwrap();
        std::fs::write(tree.join("source.rs"), b"already populated").unwrap();
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
        assert!(counters.bash_changes.get().is_none());
        let (tx, rx) = mpsc::channel();
        let _watcher = ProjectWatcher::create(
            root.clone(),
            vec![],
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(0)),
        )
        .unwrap();
        std::fs::rename(&tree, root.join("tree")).unwrap();
        let cookie = root.join(".aft-cookie-123-nonce");
        std::fs::write(&cookie, b"").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut recovered = false;
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .unwrap();
            assert!(!event.need_rescan());
            recovered |= event.paths.contains(&root.join("tree/source.rs"));
            if event.paths.contains(&cookie) {
                assert!(
                    recovered,
                    "cookie overtook recovered new-directory membership"
                );
                break;
            }
        }
    }

    use std::sync::{Condvar, Mutex, OnceLock, RwLock};
    use std::time::{Duration, Instant};

    use ignore::gitignore::GitignoreBuilder;

    #[derive(Default)]
    struct WalkGate {
        state: Mutex<(bool, usize)>,
        changed: Condvar,
    }

    fn walk_gates() -> &'static Mutex<std::collections::BTreeMap<PathBuf, Arc<WalkGate>>> {
        static GATES: OnceLock<Mutex<std::collections::BTreeMap<PathBuf, Arc<WalkGate>>>> =
            OnceLock::new();
        GATES.get_or_init(Mutex::default)
    }

    pub(crate) fn block_watch_walk(path: &Path) {
        let gate = walk_gates().lock().unwrap().get(path).cloned();
        if let Some(gate) = gate {
            let mut state = gate.state.lock().unwrap();
            state.1 += 1;
            gate.changed.notify_all();
            while !state.0 {
                state = gate.changed.wait(state).unwrap();
            }
        }
    }

    struct WalkBlock {
        path: PathBuf,
        gate: Arc<WalkGate>,
    }

    impl WalkBlock {
        fn new(path: PathBuf) -> Self {
            let gate = Arc::new(WalkGate::default());
            walk_gates()
                .lock()
                .unwrap()
                .insert(path.clone(), gate.clone());
            Self { path, gate }
        }

        fn release(&self) {
            self.gate.state.lock().unwrap().0 = true;
            self.gate.changed.notify_all();
        }

        fn wait_for_walks(&self, count: usize) {
            let (state, _) = self
                .gate
                .changed
                .wait_timeout_while(
                    self.gate.state.lock().unwrap(),
                    Duration::from_secs(5),
                    |state| state.1 < count,
                )
                .unwrap();
            let started = state.1;
            drop(state);
            assert!(started >= count, "re-inclusion walk {count} never started");
        }
    }

    impl Drop for WalkBlock {
        fn drop(&mut self) {
            self.release();
            walk_gates().lock().unwrap().remove(&self.path);
        }
    }

    #[test]
    fn watcher_review2_repair_targets_installed_not_constructing_backend() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(1));
        let (raw_out, raw_in) = mpsc::channel();
        let (walk_out, walk_in) = mpsc::channel();
        REPAIR_STARTED.set(Some(walk_out));
        let installed = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            raw_out,
            matcher.clone(),
            generation.clone(),
        )
        .unwrap();
        let (other_out, _other_in) = mpsc::channel();
        let (entered_out, entered_in) = mpsc::channel();
        let (release_out, release_in) = mpsc::channel();
        let replacement_generation = generation.clone();
        let replacement = thread::spawn(move || {
            let mut first = true;
            ProjectWatcher::create_with_watch(
                root,
                Vec::new(),
                other_out,
                matcher,
                replacement_generation,
                move |watcher, path| {
                    if std::mem::take(&mut first) {
                        entered_out.send(()).unwrap();
                        release_in.recv_timeout(Duration::from_secs(60)).unwrap();
                    }
                    watcher.watch(path, RecursiveMode::NonRecursive)
                },
            )
            .unwrap()
        });
        entered_in.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(installed
            .native_sender
            .send(Ok(mailbox::loss_event()))
            .unwrap());
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let event = raw_in
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .unwrap();
            if event.need_rescan() {
                break;
            }
        }
        let fence = installed.request_watch_repair();
        let started_on_installed = walk_in.recv_timeout(Duration::from_secs(30)).is_ok();
        let until = Instant::now() + Duration::from_secs(15);
        while started_on_installed && !fence.is_complete() && Instant::now() < until {
            thread::sleep(Duration::from_millis(5));
        }
        let covered_before_replacement = fence.is_complete();
        release_out.send(()).unwrap();
        drop(replacement.join().unwrap());
        assert!(
            started_on_installed && covered_before_replacement,
            "a constructing replacement took the installed backend's repair"
        );
    }

    #[test]
    fn watcher_review2_mandatory_repair_survives_slow_listing_in_one_walk() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let generation = Arc::new(AtomicU64::new(1));
        let (raw_out, _raw_in) = mpsc::channel();
        let (walk_out, walk_in) = mpsc::channel();
        REPAIR_STARTED.set(Some(walk_out));
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            raw_out,
            Arc::new(RwLock::new(None)),
            generation.clone(),
        )
        .unwrap();
        let listing = WalkBlock::new(root);
        let fence = watcher.request_watch_repair();
        listing.wait_for_walks(1);
        walk_in.recv_timeout(Duration::from_secs(30)).unwrap();
        // Keep the listing blocked longer than the optional planner's two-second I/O deadline.
        let restarted = walk_in.recv_timeout(Duration::from_millis(2800)).is_ok();
        let pending_while_blocked = !fence.is_complete();
        listing.release();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !fence.is_complete() {
            assert!(
                Instant::now() < deadline,
                "mandatory repair did not acknowledge"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert!(pending_while_blocked);
        assert!(
            !restarted && walk_in.try_recv().is_err(),
            "slow listing forced the same repair to walk again"
        );
    }

    #[test]
    fn watcher_review3_plan_arms_children_after_parent_entries_change() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let parent = root.join("re-included");
        let children = [parent.join("a"), parent.join("b"), parent.join("c")];
        for child in &children {
            std::fs::create_dir_all(child).unwrap();
        }
        let mut watched = fixture_watches([root.clone()]);
        let desired = [root.clone(), parent.clone()]
            .into_iter()
            .chain(children.clone())
            .collect();
        reconcile_watch_directories(
            &root,
            &mut watched,
            desired,
            &BTreeSet::new(),
            &Uncovered::default(),
            None,
            |directory, arm| {
                if arm && directory == parent {
                    let before = DirectoryIdentity::read(directory).unwrap();
                    let deadline = Instant::now() + Duration::from_secs(15);
                    loop {
                        let entry = parent.join("new-entry");
                        std::fs::write(&entry, b"").unwrap();
                        std::fs::remove_file(entry).unwrap();
                        let after = DirectoryIdentity::read(directory).unwrap();
                        assert!(before.same_inode(&after));
                        if before != after {
                            break;
                        }
                        assert!(
                            Instant::now() < deadline,
                            "fixture did not advance parent ctime"
                        );
                        thread::sleep(Duration::from_millis(2));
                    }
                }
                Ok(arm)
            },
        )
        .unwrap();
        assert!(
            children.iter().all(|child| watched.contains_key(child)),
            "a parent entry change skipped the re-included children"
        );
    }

    #[test]
    fn watcher_review3_repair_arms_each_changed_directory_once() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let parent = root.join("parent");
        let child = parent.join("child");
        let leaf = child.join("leaf");
        std::fs::create_dir_all(&leaf).unwrap();
        let boundary = crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let paths = [root.clone(), parent, child, leaf];
        let mut watched = fixture_watches(paths.clone());
        for path in &paths[1..] {
            watched.get_mut(path).unwrap().change_time.0 -= 1;
        }
        let mut arm_calls = BTreeMap::<PathBuf, usize>::new();
        reconcile_watch_directories(
            &root,
            &mut watched,
            paths.iter().cloned().collect(),
            &BTreeSet::new(),
            &Uncovered::default(),
            Some((&boundary, &matcher, &[])),
            |path, arm| {
                if arm {
                    *arm_calls.entry(path.to_path_buf()).or_default() += 1;
                }
                Ok(arm)
            },
        )
        .unwrap();
        assert_eq!(
            arm_calls,
            paths.into_iter().map(|path| (path, 1)).collect(),
            "the repair armed a directory twice"
        );
    }

    #[test]
    fn watcher_review2_changed_ctime_requires_listing_even_with_same_inode() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let boundary = crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let dir = root.join("old-watch");
        std::fs::create_dir(&dir).unwrap();
        let before = std::fs::symlink_metadata(&dir).unwrap();
        let mut installed = fixture_watches([root.clone(), dir.clone()]);
        let walked = collect_watch_directories(&boundary, &matcher, &[]);
        let late = dir.join("late");
        std::fs::create_dir(&late).unwrap();
        // Ensure the fixture has different change times even on a filesystem
        // that rounds two adjacent directory mutations to the same tick.
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let after = std::fs::symlink_metadata(&dir).unwrap();
            assert_eq!((after.dev(), after.ino()), (before.dev(), before.ino()));
            if (after.ctime(), after.ctime_nsec()) != (before.ctime(), before.ctime_nsec()) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "fixture did not advance directory ctime"
            );
            std::fs::File::create(dir.join("timestamp-tick")).unwrap();
            std::fs::remove_file(dir.join("timestamp-tick")).unwrap();
            thread::sleep(Duration::from_millis(2));
        }
        let desired = desired_watch_directories(
            walked,
            &installed,
            &matcher,
            &[],
            &root,
            true,
            &mut BTreeSet::new(),
        );
        reconcile_watch_directories(
            &root,
            &mut installed,
            desired,
            &BTreeSet::new(),
            &Uncovered::default(),
            Some((&boundary, &matcher, &[])),
            |_, arm| Ok(arm),
        )
        .unwrap();
        assert!(
            installed.contains_key(&late),
            "same inode with a different change time was rearmed without listing its child"
        );
    }

    #[test]
    fn watcher_review_repair_retry_backs_off_to_a_bounded_delay() {
        let now = Instant::now();
        let mut retry = RepairRetry::default();
        for millis in [250, 500, 1000, 2000, 4000, 8000, 8000] {
            retry.failed(now);
            assert_eq!(retry.at, Some(now + Duration::from_millis(millis)));
        }
    }

    #[test]
    fn watcher_review_repair_arms_children_created_before_parent_watch() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let missed = root.join("missed");
        let deep = missed.join("sub/deep");
        let file = deep.join("mod.rs");
        let generation = Arc::new(AtomicU64::new(1));
        let (raw_out, raw_in) = mpsc::channel();
        let (paused_out, paused_in) = mpsc::channel();
        let (resume_out, resume_in) = mpsc::channel();
        ALLOW_NATIVE_PATH.set(Some(file.clone()));
        let missed_for_watch = missed.clone();
        let mut pause_once = true;
        let watcher = ProjectWatcher::create_with_watch(
            root,
            Vec::new(),
            raw_out,
            Arc::new(RwLock::new(None)),
            generation.clone(),
            move |watcher, path| {
                if path == missed_for_watch && std::mem::take(&mut pause_once) {
                    paused_out.send(()).unwrap();
                    resume_in.recv_timeout(Duration::from_secs(30)).unwrap();
                }
                watcher.watch(path, RecursiveMode::NonRecursive)
            },
        )
        .unwrap();
        // Hide the native create, as if overflow dropped it. Wait until the
        // recovery walk has finished looking at the parent but not armed it.
        std::fs::create_dir(&missed).unwrap();
        let repair = watcher.request_watch_repair();
        paused_in.recv_timeout(Duration::from_secs(30)).unwrap();
        std::fs::create_dir_all(&deep).unwrap();
        std::fs::write(&file, "v1").unwrap();
        resume_out.send(()).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !repair.is_complete() {
            assert!(Instant::now() < deadline, "repair never acknowledged");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "v1");
        assert_eq!(
            watcher.watched_directory_count(),
            4,
            "repair acknowledged while a directory was still unwatched"
        );
        std::fs::write(&file, "v2").unwrap();
        loop {
            let event = raw_in
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .unwrap();
            if event.paths.contains(&file)
                && crate::watcher_filter::watcher_event_invalidates(&event.kind)
            {
                break;
            }
        }
    }

    #[test]
    fn watcher_review_large_initial_tree_does_not_overflow_native_queue() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let directory_count = mailbox::NATIVE_QUEUE_CAPACITY + 1;
        for index in 0..directory_count {
            std::fs::create_dir(root.join(index.to_string())).unwrap();
        }
        let (raw_out, raw_in) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            raw_out,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
        )
        .unwrap();
        assert_eq!(watcher.watched_directory_count(), directory_count + 1);
        let barrier = root.join("barrier.rs");
        std::fs::write(&barrier, "barrier").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let event = raw_in
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .unwrap();
            assert!(
                !event.need_rescan(),
                "watch registration overflowed its own event queue: {event:?}"
            );
            if event.paths.contains(&barrier) {
                break;
            }
        }
    }

    #[test]
    fn watcher_review_one_native_loss_starts_one_repair_walk() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let barrier = root.join("barrier");
        let generation = Arc::new(AtomicU64::new(1));
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
        let (raw_out, raw_in) = mpsc::channel();
        let (started_out, started_in) = mpsc::channel();
        REPAIR_STARTED.set(Some(started_out));
        ALLOW_NATIVE_PATH.set(Some(barrier.clone()));
        let watcher = ProjectWatcher::create(
            root,
            Vec::new(),
            raw_out,
            Arc::new(RwLock::new(None)),
            generation.clone(),
        )
        .unwrap();
        let send = |event| assert!(watcher.native_sender.send(Ok(event)).unwrap());
        send(mailbox::loss_event());
        let deadline = Instant::now() + Duration::from_secs(15);
        let barrier = || {
            send(Event::new(EventKind::Create(CreateKind::File)).add_path(barrier.clone()));
            loop {
                let event = raw_in
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .unwrap();
                if event.paths.contains(&barrier) {
                    break;
                }
            }
        };
        barrier();
        let repair_slot = WatchRepairSlot::default();
        watcher.install_watch_repair_slot(&repair_slot);
        assert_eq!(
            repair_slot.pending_native_recovery(),
            Some((1, crate::watcher_filter::RescanReason::NativeMailboxFull))
        );
        // Let the generation wake reach the backend before requesting its repair.
        generation.fetch_add(1, Ordering::Release);
        counters.wake_for_matcher(&generation);
        barrier();
        let repair = repair_slot.request_watch_repair();
        while !repair.is_complete() {
            assert!(Instant::now() < deadline, "repair never acknowledged");
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            started_in.try_iter().count(),
            1,
            "the backend started a second walk for the same loss"
        );
    }

    #[test]
    fn index_store_regression_inotify_repair_precedes_content_scan() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let directory = root.join("newdir");
        let file = directory.join("mod.rs");
        let matcher = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(1));
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
        let (sender, receiver) = mpsc::channel();
        DROP_CREATE.set(Some(directory.clone()));
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            sender,
            matcher,
            generation.clone(),
        )
        .unwrap();
        // Drop the native create notification but leave the directory on disk,
        // as if the kernel overflowed before the backend could see it.
        let repair_walk = WalkBlock::new(root);
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(&file, "version 1").unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let notice = receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("did not receive the injected loss")
                .unwrap();
            if notice.need_rescan() {
                break;
            }
        }

        generation.fetch_add(1, Ordering::Release);
        counters.wake_for_matcher(&generation);
        let repair = watcher.request_watch_repair();
        repair_walk.wait_for_walks(1);
        assert_eq!(watcher.watched_directory_count(), 1);
        let mut scanned = repair
            .is_complete()
            .then(|| std::fs::read_to_string(&file).unwrap());
        std::fs::write(&file, "version 2").unwrap();
        repair_walk.release();

        let deadline = Instant::now() + Duration::from_secs(15);
        while !repair.is_complete() {
            assert!(
                Instant::now() < deadline,
                "repair never armed the new directory"
            );
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(watcher.watched_directory_count(), 2);
        if scanned.is_none() {
            scanned = Some(std::fs::read_to_string(&file).unwrap());
        }
        let barrier = directory.join("barrier.rs");
        std::fs::write(&barrier, "barrier").unwrap();
        loop {
            let event = receiver
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .unwrap();
            assert!(
                matches!(event.kind, EventKind::Access(_)) || !event.paths.contains(&file),
                "the intervening edit was unexpectedly observed: {event:?}"
            );
            if event.paths.contains(&barrier) {
                break;
            }
        }
        assert_eq!(
            scanned.as_deref(),
            Some("version 2"),
            "an authoritative scan missed the edit before watch repair"
        );
    }

    #[test]
    fn index_store_regression_native_repair_follows_pre_loss_removal() {
        use notify::event::RemoveKind;

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let directory = root.join("recreated");
        let blocker = root.join("blocker");
        let barrier_path = directory.join("barrier.rs");
        std::fs::create_dir(&directory).unwrap();
        let (raw_out, raw_in) = mpsc::channel();
        let (started_out, started_in) = mpsc::channel();
        let (paused_out, paused_in) = mpsc::channel();
        let (release_out, release_in) = mpsc::channel();
        let (installed_out, installed_in) = mpsc::channel();
        REPAIR_STARTED.set(Some(started_out));
        ALLOW_NATIVE_PATH.set(Some(barrier_path.clone()));
        let blocker_for_watch = blocker.clone();
        let generation = Arc::new(AtomicU64::new(1));
        let mut pause_once = true;
        let watcher = ProjectWatcher::create_with_watch(
            root.clone(),
            Vec::new(),
            raw_out,
            Arc::new(RwLock::new(None)),
            generation.clone(),
            move |watcher, path| {
                if path == blocker_for_watch && std::mem::take(&mut pause_once) {
                    paused_out.send(()).unwrap();
                    release_in.recv_timeout(Duration::from_secs(60)).unwrap();
                }
                watcher.watch(path, RecursiveMode::NonRecursive)?;
                let _ = installed_out.send(path.to_path_buf());
                Ok(())
            },
        )
        .unwrap();
        while installed_in.try_recv().is_ok() {}
        std::fs::create_dir(&blocker).unwrap();
        let send = |event| watcher.native_sender.send(Ok(event)).unwrap();
        let create = || Event::new(EventKind::Create(CreateKind::Folder));
        assert!(send(create().add_path(blocker)));
        paused_in.recv_timeout(Duration::from_secs(30)).unwrap();

        std::fs::remove_dir(&directory).unwrap();
        std::fs::create_dir(&directory).unwrap();
        for _ in 0..mailbox::NATIVE_QUEUE_CAPACITY - 1 {
            assert!(send(Event::new(EventKind::Other)));
        }
        assert!(send(
            Event::new(EventKind::Remove(RemoveKind::Folder)).add_path(directory.clone())
        ));
        assert!(!send(create().add_path(directory.clone())));
        release_out.send(()).unwrap();

        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let event = raw_in
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .unwrap();
            if event.need_rescan() {
                break;
            }
        }
        let _repair = watcher.request_watch_repair();

        let watched_at_repair = started_in.recv_timeout(Duration::from_secs(30)).unwrap();
        assert!(
            !watched_at_repair.contains(&directory),
            "repair started before processing the queued removal of the old directory"
        );
        let deadline = Instant::now() + Duration::from_secs(15);
        while installed_in
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap()
            != directory
        {}
        std::fs::write(&barrier_path, "watched after repair").unwrap();
        loop {
            let event = raw_in
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .unwrap();
            if event.paths.contains(&barrier_path) {
                break;
            }
        }
    }

    struct ReincludeFixture {
        // Release blocked helpers before joining the watcher, including on panic.
        block: WalkBlock,
        watcher: ProjectWatcher,
        root: tempfile::TempDir,
        rx: mpsc::Receiver<notify::Result<Event>>,
        watch_rx: mpsc::Receiver<PathBuf>,
        counters: Arc<crate::watcher_backend::counters::WatcherCounters>,
    }

    impl ReincludeFixture {
        fn new() -> Self {
            let root = tempfile::tempdir().unwrap();
            std::fs::create_dir_all(root.path().join("generated/nested")).unwrap();
            std::fs::create_dir(root.path().join("healthy")).unwrap();
            let canonical_root = std::fs::canonicalize(root.path()).unwrap();
            std::fs::write(root.path().join(".gitignore"), "generated/\n").unwrap();
            let mut builder = GitignoreBuilder::new(&canonical_root);
            builder.add(root.path().join(".gitignore"));
            let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
            let generation = Arc::new(AtomicU64::new(1));
            let counters =
                crate::watcher_backend::counters::watcher_counters_for_root(&canonical_root);
            let (tx, rx) = mpsc::channel();
            let (watch_tx, watch_rx) = mpsc::channel();
            let mut initial = true;
            let watcher = ProjectWatcher::create_with_plan(
                canonical_root.clone(),
                Vec::new(),
                tx,
                matcher.clone(),
                generation.clone(),
                move |watcher, path| {
                    watcher.watch(path, RecursiveMode::NonRecursive)?;
                    let _ = watch_tx.send(path.to_path_buf());
                    Ok(())
                },
                move |root, matcher| {
                    if std::mem::take(&mut initial) {
                        derive_watcher_exclusion_plan(root, matcher, Some(WATCHER_EXCLUSION_LIMIT))
                    } else {
                        Err(crate::watcher_filter::ExclusionPlanUnavailable::WorkerDisconnected)
                    }
                },
            )
            .unwrap();
            assert_eq!(watcher.watched_directory_count(), 2);
            while watch_rx.try_recv().is_ok() {}
            let path = canonical_root.join("generated");
            let gate = Arc::new(WalkGate::default());
            walk_gates()
                .lock()
                .unwrap()
                .insert(path.clone(), gate.clone());
            let block = WalkBlock { path, gate };
            *matcher.write().unwrap() = None;
            generation.fetch_add(1, Ordering::Release);
            counters.wake_for_matcher(&generation);
            block.wait_for_walks(1);
            Self {
                block,
                watcher,
                root,
                rx,
                watch_rx,
                counters,
            }
        }

        fn wait_until_watched(&self) {
            let deadline = Instant::now() + Duration::from_secs(15);
            while self.watcher.watched_directory_count() != 4 && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
            assert_eq!(self.watcher.watched_directory_count(), 4);
        }
    }

    #[test]
    fn reinclude_blocked_walk_keeps_healthy_events_flowing() {
        let fixture = ReincludeFixture::new();
        let path = fixture.root.path().join("healthy/still-watched.rs");
        std::fs::write(&path, "source").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let event = fixture
                .rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("healthy folder event stalled behind the re-inclusion walk")
                .unwrap();
            if event.paths.contains(&path) {
                break;
            }
        }
        assert!(!fixture.block.gate.state.lock().unwrap().0);
        fixture.block.release();
        fixture.wait_until_watched();
    }

    #[test]
    fn reinclude_completed_walk_restores_descendant_events() {
        let fixture = ReincludeFixture::new();
        fixture.block.release();
        fixture.wait_until_watched();
        let path = fixture.root.path().join("generated/nested/restored.rs");
        std::fs::write(&path, "source").unwrap();
        wait_for_paths(&fixture.rx, &[path]);
    }

    #[test]
    fn reinclude_completed_walk_keeps_recreated_directory_watches() {
        let fixture = ReincludeFixture::new();
        let directory = fixture.root.path().join("generated");
        let nested = directory.join("nested");
        // Keep the old inode allocated so delete/recreate cannot reuse it.
        let _old_directory = std::fs::File::open(&directory).unwrap();
        let old_identity = DirectoryIdentity::read(&directory).unwrap();
        std::fs::remove_dir_all(&directory).unwrap();
        std::fs::create_dir_all(&nested).unwrap();
        assert_ne!(DirectoryIdentity::read(&directory), Some(old_identity));
        let files = [directory.join("direct.rs"), nested.join("descendant.rs")];
        for path in &files {
            std::fs::write(path, "before rebuild").unwrap();
        }
        // The nested create may precede its parent's watch. The arrival walk
        // must report the affected files, not its own opens of directories.
        wait_for_paths(&fixture.rx, &files);
        fixture.wait_until_watched();

        fixture.block.release();
        // Reconciliation reinstalls healthy last, after deciding which of the
        // replacement watches to retain. A watch count alone is already four
        // before the helper finishes and cannot acknowledge its application.
        let healthy = fixture.root.path().join("healthy");
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let installed = fixture
                .watch_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("completed helper walk was never reconciled");
            if installed == healthy {
                break;
            }
        }
        // Drain earlier kernel events before editing the same files again.
        let barrier = healthy.join("after-rebuild.rs");
        std::fs::write(&barrier, "barrier").unwrap();
        wait_for_paths(&fixture.rx, &[barrier]);
        for path in &files {
            std::fs::write(path, "after rebuild").unwrap();
            wait_for_event(
                &fixture.rx,
                &format!("post-rebuild edit of {path:?}"),
                |event| {
                    matches!(event.kind, EventKind::Modify(ModifyKind::Data(_)))
                        && event.paths.contains(path)
                },
            );
        }
    }

    #[test]
    fn reinclude_walk_timeout_is_visible_and_retried() {
        let fixture = ReincludeFixture::new();
        let deadline = Instant::now() + Duration::from_secs(4);
        loop {
            let health = fixture.counters.snapshot().exclusion_planning.unwrap();
            if health.last_failure == Some("io_deadline") {
                assert_eq!(health.status, "retrying");
                break;
            }
            assert!(
                Instant::now() < deadline,
                "walk timeout missing from health: {health:?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(fixture.watcher.watched_directory_count(), 2);
        fixture.block.wait_for_walks(2);
        fixture.block.release();
        fixture.wait_until_watched();
    }

    #[test]
    fn completed_walk_rejects_symlink_replacement_before_apply() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("collected");
        let child = directory.join("nested");
        std::fs::create_dir_all(&child).unwrap();
        let matcher = Arc::new(RwLock::new(Some(Arc::new(
            GitignoreBuilder::new(&root).build().unwrap().into(),
        ))));
        let walked = collect_watch_directories(
            &crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap(),
            &matcher,
            &[],
        );
        let target = tempfile::tempdir().unwrap();
        let moved = target.path().join("moved");
        std::fs::rename(&directory, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &directory).unwrap();
        let new_directory = root.join("newly-watched");
        std::fs::create_dir(&new_directory).unwrap();
        let desired = desired_watch_directories(
            walked,
            &fixture_watches([directory.clone(), child.clone(), new_directory.clone()]),
            &matcher,
            &[],
            &root,
            false,
            &mut BTreeSet::new(),
        );
        let mut installed = DirectoryWatches::new();
        reconcile_watch_directories(
            &root,
            &mut installed,
            desired,
            &BTreeSet::new(),
            &Uncovered::default(),
            None,
            |_, install| Ok(install),
        )
        .unwrap();
        assert!(
            installed.contains_key(&root),
            "unchanged root must be watched"
        );
        assert!(
            installed.contains_key(&new_directory),
            "new watches must survive"
        );
        assert!(
            !installed.contains_key(&directory),
            "stale helper result installed a watch on a replacement symlink"
        );
        assert!(
            !installed.contains_key(&child),
            "unchanged child inode below a replacement symlink must not be watched"
        );
    }

    #[test]
    fn completed_walk_rejects_replaced_directory_identity() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let directory = root.join("collected");
        std::fs::create_dir(&directory).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let walked = collect_watch_directories(
            &crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap(),
            &matcher,
            &[],
        );
        std::fs::rename(&directory, root.join("old-directory")).unwrap();
        std::fs::create_dir(&directory).unwrap();
        assert_eq!(
            desired_watch_directories(
                walked,
                &DirectoryWatches::new(),
                &matcher,
                &[],
                &root,
                false,
                &mut BTreeSet::new()
            ),
            BTreeSet::from([root]),
            "a replacement directory must be planned from its own create event"
        );
    }

    #[test]
    fn matcher_symlink_resolution_does_not_block_healthy_events() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir(root.join("healthy")).unwrap();
        let mut builder = GitignoreBuilder::new(&root);
        builder.add_line(None, "*.tmp").unwrap();
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let (tx, rx) = mpsc::channel();
        let (installed_tx, installed_rx) = mpsc::channel();
        let _watcher = ProjectWatcher::create_with_watch(
            root.clone(),
            Vec::new(),
            tx,
            matcher.clone(),
            Arc::new(AtomicU64::new(1)),
            move |watcher, path| {
                watcher.watch(path, RecursiveMode::NonRecursive)?;
                installed_tx.send(path.to_path_buf()).unwrap();
                Ok(())
            },
        )
        .unwrap();
        let incoming = tempfile::tempdir().unwrap();
        std::fs::create_dir(incoming.path().join("tree")).unwrap();
        let external_target = incoming.path().join("source.rs");
        std::fs::write(&external_target, "external source").unwrap();
        std::os::unix::fs::symlink(&external_target, incoming.path().join("tree/link.tmp"))
            .unwrap();
        // WalkBlock pauses canonicalize_watcher_path for this link to simulate
        // an unavailable drive. Its Drop releases the pause before the watcher
        // joins its backend thread, even when an assertion panics.
        let link = root.join("incoming/link.tmp");
        let block = WalkBlock::new(link.clone());
        std::fs::rename(incoming.path().join("tree"), root.join("incoming")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let installed = installed_rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("new directory was not watched");
            if installed == root.join("incoming") {
                break;
            }
        }
        let healthy = root.join("healthy/change.rs");
        std::fs::write(&healthy, "source").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("healthy folder event stalled behind matcher symlink resolution")
                .unwrap();
            if event.paths.contains(&healthy) {
                break;
            }
        }
        assert_eq!(block.gate.state.lock().unwrap().1, 0);
        assert!(
            watcher_path_is_ignored_by_matcher(&matcher, &link, &root),
            "matcher must use the link's lexical name, not its external target"
        );
    }

    #[test]
    fn new_tree_scans_only_directory_creates_renames_and_changed_boundaries() {
        let path = PathBuf::from("/project/deep/source.rs");
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Remove(notify::event::RemoveKind::File),
            EventKind::Remove(notify::event::RemoveKind::Folder),
            EventKind::Modify(ModifyKind::Data(notify::event::DataChange::Content)),
            EventKind::Modify(ModifyKind::Metadata(notify::event::MetadataKind::Any)),
        ] {
            let event = Event::new(kind).add_path(path.clone());
            assert!(new_tree_event_paths(&event, &[]).is_empty());
        }
        for kind in [
            EventKind::Create(CreateKind::Folder),
            EventKind::Modify(ModifyKind::Name(RenameMode::Any)),
        ] {
            let event = Event::new(kind).add_path(path.clone());
            assert_eq!(
                new_tree_event_paths(&event, &[]),
                BTreeSet::from([path.clone()])
            );
        }
        let removed = Event::new(EventKind::Remove(notify::event::RemoveKind::File));
        assert_eq!(
            new_tree_event_paths(&removed, &[path.clone()]),
            BTreeSet::from([path])
        );
    }

    #[test]
    fn watcher_scans_skip_different_devices_and_symlinks() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let mounted = root.join("mounted");
        std::fs::create_dir_all(mounted.join("deep")).unwrap();
        std::fs::create_dir(root.join("local")).unwrap();
        std::os::unix::fs::symlink(&mounted, root.join("linked")).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        crate::watcher_filter::EXCLUSION_TEST_DEVICE
            .with(|device| *device.borrow_mut() = Some(mounted));
        let initial = collect_watch_directories(
            &crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap(),
            &matcher,
            &[],
        );
        let (_, added, _) = walk_new_tree(
            &root,
            &matcher,
            &[],
            100,
            Instant::now() + Duration::from_secs(1),
            |_| {},
        );
        crate::watcher_filter::EXCLUSION_TEST_DEVICE.with(|device| *device.borrow_mut() = None);
        let expected = BTreeSet::from([root.clone(), root.join("local")]);
        assert_eq!(initial.into_keys().collect::<BTreeSet<_>>(), expected);
        assert_eq!(added, expected);
    }

    #[test]
    fn new_directory_scan_rejects_a_symlink_root() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let destination = root.join("real");
        std::fs::create_dir(&destination).unwrap();
        let link = root.join("linked");
        std::os::unix::fs::symlink(&destination, &link).unwrap();
        let mut watched = DirectoryWatches::new();
        watch_new_tree(
            &link,
            &crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap(),
            &Arc::new(RwLock::new(None)),
            &[],
            &mut watched,
            &Uncovered::default(),
            None,
            |_| panic!("symlink must not be watched"),
        )
        .unwrap();
        assert!(watched.is_empty());
    }

    #[test]
    fn a_listing_that_fails_part_way_leaves_its_directory_uncovered() {
        let directory = Path::new("folder");
        let mut uncovered = BTreeSet::new();
        assert_eq!(read_entry(directory, Ok(1), &mut uncovered), Some(1));
        let gone = Err::<u8, _>(std::io::ErrorKind::NotFound.into());
        assert_eq!(read_entry(directory, gone, &mut uncovered), None);
        assert!(uncovered.is_empty());
        let failed = Err::<u8, _>(std::io::ErrorKind::Other.into());
        assert_eq!(read_entry(directory, failed, &mut uncovered), None);
        assert_eq!(uncovered, BTreeSet::from([directory.to_path_buf()]));
    }

    #[test]
    fn an_entry_of_unknown_type_leaves_its_directory_uncovered_only_when_denied() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path();
        let mut uncovered = BTreeSet::new();
        let known = std::fs::metadata(directory).unwrap().file_type();
        assert!(entry_is_directory(directory, Ok(known), &mut uncovered));
        let gone = Err(std::io::ErrorKind::NotFound.into());
        assert!(!entry_is_directory(directory, gone, &mut uncovered));
        assert!(uncovered.is_empty());
        let denied = Err(std::io::ErrorKind::PermissionDenied.into());
        assert!(!entry_is_directory(directory, denied, &mut uncovered));
        assert_eq!(uncovered, BTreeSet::from([directory.to_path_buf()]));
    }

    #[test]
    fn removed_directory_prunes_descendant_watches() {
        let mut watched = fixture_watches([
            PathBuf::from("/root"),
            PathBuf::from("/root/gone"),
            PathBuf::from("/root/gone/nested"),
            PathBuf::from("/root/keep"),
        ]);
        let mut removed = Vec::new();
        forget_removed_watch_paths(&mut watched, &[PathBuf::from("/root/gone")], |path| {
            removed.push(path.to_path_buf())
        });
        assert_eq!(
            watched.into_keys().collect::<BTreeSet<_>>(),
            BTreeSet::from([PathBuf::from("/root"), PathBuf::from("/root/keep")])
        );
        assert_eq!(removed.len(), 2);
    }

    thread_local! {
        pub(super) static WATCHES_VISITED: std::cell::Cell<usize> =
            const { std::cell::Cell::new(0) };
    }

    #[test]
    fn removals_look_only_at_the_watches_below_them() {
        const DIRECTORIES: usize = 2_000;
        let identity = || DirectoryIdentity {
            device: 0,
            inode: 0,
            change_time: (0, 0),
        };
        let mut watched = (0..DIRECTORIES)
            .map(|index| (PathBuf::from(format!("/root/dir{index:04}")), identity()))
            .chain(
                [
                    "/root",
                    "/root/gone",
                    "/root/gone/a",
                    "/root/gone/a/deep",
                    "/root/gone-too",
                    "/root/gone.d/a",
                ]
                .map(|path| (PathBuf::from(path), identity())),
            )
            .collect::<DirectoryWatches>();
        let before = watched.len();
        let visits = |watched: &mut DirectoryWatches, paths: &[PathBuf]| {
            let mut unwatched = Vec::new();
            WATCHES_VISITED.with(|count| count.set(0));
            forget_removed_watch_paths(watched, paths, |path| {
                unwatched.push(path.to_str().unwrap().to_string());
            });
            (unwatched, WATCHES_VISITED.with(std::cell::Cell::get))
        };

        // Deleted files: one look each, however many directories are watched.
        // No look at all would mean that nothing counts them any more.
        for index in 0..DIRECTORIES {
            let file = PathBuf::from(format!("/root/dir{index:04}/file.txt"));
            let (unwatched, visited) = visits(&mut watched, &[file]);
            assert!(unwatched.is_empty());
            assert_eq!(visited, 1, "watches visited for one file");
        }
        assert_eq!(watched.len(), before);

        // Overlapping removals, in no order: each watch goes once, in path
        // order, and a sibling whose name only starts the same stays.
        let paths = ["/root/gone/a", "/root/missing", "/root/gone", "/root/gone"];
        let (unwatched, visited) = visits(&mut watched, &paths.map(PathBuf::from));
        assert_eq!(
            unwatched,
            ["/root/gone", "/root/gone/a", "/root/gone/a/deep"]
        );
        assert!(
            (unwatched.len()..=12).contains(&visited),
            "{visited} watches visited"
        );
        assert_eq!(watched.len(), before - 3);
        for kept in ["/root", "/root/gone-too", "/root/gone.d/a"] {
            assert!(watched.contains_key(Path::new(kept)), "{kept}");
        }
    }

    #[test]
    fn rebuild_reinstalls_retained_watch_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let retained = root.join("retained");
        let dropped = root.join("dropped");
        std::fs::create_dir(&retained).unwrap();
        let mut installed = fixture_watches([root.clone(), retained.clone(), dropped.clone()]);
        let desired = BTreeSet::from([root.clone(), retained.clone()]);
        let mut watched = Vec::new();
        let mut unwatched = Vec::new();
        reconcile_watch_directories(
            &root,
            &mut installed,
            desired.clone(),
            &BTreeSet::new(),
            &Uncovered::default(),
            None,
            |path, install| {
                if install {
                    watched.push(path.to_path_buf());
                } else {
                    unwatched.push(path.to_path_buf());
                }
                Ok(install)
            },
        )
        .unwrap();
        assert_eq!(installed.into_keys().collect::<BTreeSet<_>>(), desired);
        assert_eq!(watched, vec![root, retained]);
        assert_eq!(unwatched, vec![dropped]);
    }

    fn fixture_watches<const N: usize>(paths: [PathBuf; N]) -> DirectoryWatches {
        paths
            .into_iter()
            .map(|path| {
                let identity = DirectoryIdentity::read(&path).unwrap_or(DirectoryIdentity {
                    device: 0,
                    inode: 0,
                    change_time: (0, 0),
                });
                (path, identity)
            })
            .collect()
    }

    #[test]
    fn watch_root_below_infrastructure_ancestor_is_not_skipped() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("target/project");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("target/generated")).unwrap();
        let matcher = Arc::new(RwLock::new(Some(Arc::new(
            GitignoreBuilder::new(&root).build().unwrap().into(),
        ))));
        assert_eq!(
            collect_watch_directories(
                &crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap(),
                &matcher,
                &[]
            )
            .into_keys()
            .collect::<BTreeSet<_>>(),
            BTreeSet::from([root.clone(), root.join("src")])
        );
    }

    use super::*;

    #[test]
    fn vanished_directory_does_not_stop_root_watch() {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let vanished = canonical_root.join("ephemeral");
        let counters = crate::watcher_backend::counters::watcher_counters_for_root(&canonical_root);
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create_with_watch(
            canonical_root.clone(),
            Vec::new(),
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
            {
                let vanished = vanished.clone();
                move |watcher, path| {
                    if path == vanished {
                        std::fs::remove_dir(&vanished).unwrap();
                    }
                    watcher.watch(path, RecursiveMode::NonRecursive)
                }
            },
        )
        .unwrap();
        std::fs::create_dir(&vanished).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while counters.snapshot().watch_lost_races_total == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(counters.snapshot().watch_lost_races_total, 1);
        assert_eq!(watcher.watched_directory_count(), 1);

        let later = canonical_root.join("later.txt");
        std::fs::write(&later, "still watched").unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("root event after vanished directory")
                .expect("backend should remain available");
            if event.paths.contains(&later) {
                break;
            }
        }
    }

    #[test]
    fn a_refused_directory_leaves_the_reports_incomplete_until_it_is_watched_or_gone() {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

        // SAFETY: geteuid has no arguments and does not access caller memory.
        if unsafe { libc::geteuid() } == 0 {
            return; // Root can watch a mode-000 directory.
        }
        // The directory is there before the watcher starts, or appears later.
        for present_at_start in [true, false] {
            for removed in [true, false] {
                let temp = tempfile::tempdir().unwrap();
                let root = temp.path().canonicalize().unwrap();
                let hidden = root.join("hidden");
                let create = || {
                    std::fs::DirBuilder::new()
                        .mode(0o000)
                        .create(&hidden)
                        .unwrap()
                };
                if present_at_start {
                    create();
                }
                let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
                let (tx, _rx) = mpsc::channel();
                let watcher = ProjectWatcher::create(
                    root.clone(),
                    Vec::new(),
                    tx,
                    Arc::new(RwLock::new(None)),
                    Arc::new(AtomicU64::new(1)),
                )
                .unwrap();
                let wait_until = |done: &dyn Fn() -> bool, what: &str| {
                    let deadline = Instant::now() + Duration::from_secs(30);
                    while !done() {
                        assert!(
                            Instant::now() < deadline,
                            "{what}: present_at_start={present_at_start} removed={removed}"
                        );
                        thread::sleep(Duration::from_millis(5));
                    }
                };
                let mut before = 0;
                if !present_at_start {
                    before = counters.reporting_breaks().unwrap();
                    create();
                }
                wait_until(
                    &|| counters.reporting_breaks().is_none(),
                    "the refused directory was not noted",
                );
                assert_eq!(watcher.watched_directory_count(), 1);

                if removed {
                    std::fs::remove_dir(&hidden).unwrap();
                } else {
                    std::fs::set_permissions(&hidden, std::fs::Permissions::from_mode(0o700))
                        .unwrap();
                }
                wait_until(
                    &|| {
                        counters
                            .reporting_breaks()
                            .is_some_and(|breaks| breaks > before)
                    },
                    "the reports stayed incomplete",
                );
                let watched = if removed { 1 } else { 2 };
                wait_until(
                    &|| watcher.watched_directory_count() == watched,
                    "the directory was not watched again",
                );
            }
        }
    }

    /// A watched root holding `hidden/nested/seed.rs`, with `hidden` at `mode`.
    struct HiddenTree {
        root: PathBuf,
        hidden: PathBuf,
        nested: PathBuf,
        counters: Arc<crate::watcher_backend::counters::WatcherCounters>,
        _temp: tempfile::TempDir,
    }

    impl HiddenTree {
        /// `None` as root, which can open a directory of any mode.
        fn new(mode: u32) -> Option<Self> {
            // SAFETY: geteuid has no arguments and does not access caller memory.
            if unsafe { libc::geteuid() } == 0 {
                return None;
            }
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let hidden = root.join("hidden");
            let nested = hidden.join("nested");
            std::fs::create_dir_all(&nested).unwrap();
            std::fs::write(nested.join("seed.rs"), "").unwrap();
            let counters = crate::watcher_backend::counters::watcher_counters_for_root(&root);
            let tree = Self {
                root,
                hidden,
                nested,
                counters,
                _temp: temp,
            };
            tree.set_mode(mode);
            Some(tree)
        }

        fn set_mode(&self, mode: u32) {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(&self.hidden, mode).unwrap();
        }

        fn complete(&self) -> bool {
            self.counters.reporting_breaks().is_some()
        }

        fn wait_until_complete(&self) {
            let deadline = Instant::now() + Duration::from_secs(30);
            while !self.complete() {
                assert!(Instant::now() < deadline, "the reports stayed incomplete");
                thread::sleep(Duration::from_millis(5));
            }
        }

        /// Writes `path` and waits for the backend to report it, and with it
        /// everything that happened before.
        fn write_and_wait(&self, path: &Path, rx: &mpsc::Receiver<notify::Result<Event>>) {
            std::fs::write(path, "later").unwrap();
            wait_for_path(path, rx);
        }
    }

    impl Drop for HiddenTree {
        fn drop(&mut self) {
            if self.hidden.exists() {
                self.set_mode(0o700);
            }
        }
    }

    fn wait_for_path(path: &Path, rx: &mpsc::Receiver<notify::Result<Event>>) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|error| panic!("{} was not reported: {error}", path.display()));
            if event.is_ok_and(|event| event.paths.iter().any(|reported| reported == path)) {
                return;
            }
        }
    }

    #[test]
    fn a_refused_directory_that_is_also_an_extra_watch_path_recovers() {
        for removed in [true, false] {
            let Some(tree) = HiddenTree::new(0o000) else {
                return;
            };
            if removed {
                // Only an empty directory can be removed without permissions.
                tree.set_mode(0o700);
                std::fs::remove_dir_all(&tree.nested).unwrap();
                tree.set_mode(0o000);
            }
            let (tx, _rx) = mpsc::channel();
            let _watcher = ProjectWatcher::create(
                tree.root.clone(),
                vec![tree.hidden.clone()],
                tx,
                Arc::new(RwLock::new(None)),
                Arc::new(AtomicU64::new(1)),
            )
            .unwrap();
            assert!(!tree.complete());
            if removed {
                std::fs::remove_dir(&tree.hidden).unwrap();
            } else {
                tree.set_mode(0o700);
            }
            tree.wait_until_complete();
        }
    }

    #[test]
    fn a_directory_without_search_permission_is_not_covered() {
        for mode_at_start in [0o000, 0o400] {
            let Some(tree) = HiddenTree::new(mode_at_start) else {
                return;
            };
            let (tx, rx) = mpsc::channel();
            let watcher = ProjectWatcher::create(
                tree.root.clone(),
                Vec::new(),
                tx,
                Arc::new(RwLock::new(None)),
                Arc::new(AtomicU64::new(1)),
            )
            .unwrap();
            // The directory itself can be watched now, but not what is in it.
            tree.set_mode(0o400);
            tree.write_and_wait(&tree.root.join("marker"), &rx);
            assert_eq!(watcher.watched_directory_count(), 2);
            assert!(!tree.complete(), "start mode {mode_at_start:o}");

            tree.set_mode(0o700);
            wait_for_path(&tree.nested.join("seed.rs"), &rx);
            tree.wait_until_complete();
            tree.write_and_wait(&tree.nested.join("later.rs"), &rx);
            assert_eq!(watcher.watched_directory_count(), 3);
        }
    }

    #[test]
    fn permissions_that_change_during_a_rebuild_leave_no_gap() {
        // The directory opens while the rebuild applies its result, or closes
        // then and opens later.
        for (closes, ignored_at_start) in
            [(false, false), (false, true), (true, false), (true, true)]
        {
            let Some(tree) = HiddenTree::new(if closes { 0o700 } else { 0o000 }) else {
                return;
            };
            let mut builder = GitignoreBuilder::new(&tree.root);
            if ignored_at_start {
                builder.add_line(None, "hidden/").unwrap();
            }
            let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
            let generation = Arc::new(AtomicU64::new(1));
            let (tx, rx) = mpsc::channel();
            let (entered_out, entered) = mpsc::channel();
            let (release, release_in) = mpsc::channel::<()>();
            let root = tree.root.clone();
            let mut root_watches = 0;
            let watcher = ProjectWatcher::create_with_watch(
                tree.root.clone(),
                Vec::new(),
                tx,
                matcher.clone(),
                generation.clone(),
                move |watcher, path| {
                    if path == root {
                        root_watches += 1;
                        if root_watches == 2 {
                            entered_out.send(()).unwrap();
                            release_in.recv_timeout(Duration::from_secs(60)).unwrap();
                        }
                    }
                    watcher.watch(path, RecursiveMode::NonRecursive)
                },
            )
            .unwrap();
            assert_eq!(tree.complete(), closes || ignored_at_start);

            *matcher.write().unwrap() = Some(Arc::new(
                GitignoreBuilder::new(&tree.root).build().unwrap().into(),
            ));
            generation.fetch_add(1, Ordering::Release);
            tree.counters.wake_for_matcher(&generation);
            // The rebuild has walked the tree and applies its result, so it
            // meets the new permissions before their event is read.
            entered.recv_timeout(Duration::from_secs(30)).unwrap();
            tree.set_mode(if closes { 0o400 } else { 0o700 });
            release.send(()).unwrap();
            if closes {
                let deadline = Instant::now() + Duration::from_secs(30);
                while watcher.watched_directory_count() != 2 {
                    assert!(Instant::now() < deadline, "the rebuild was not applied");
                    thread::sleep(Duration::from_millis(5));
                }
                tree.set_mode(0o700);
            }

            wait_for_path(&tree.nested.join("seed.rs"), &rx);
            tree.wait_until_complete();
            tree.write_and_wait(&tree.nested.join("later.rs"), &rx);
            assert_eq!(watcher.watched_directory_count(), 3);
        }
    }

    #[test]
    fn a_rebuild_does_not_report_a_directory_that_stays_uncovered() {
        for mode in [0o000, 0o400] {
            let Some(tree) = HiddenTree::new(mode) else {
                return;
            };
            tree.set_mode(0o700);
            std::fs::write(tree.hidden.join(".gitignore"), "").unwrap();
            tree.set_mode(mode);
            let (tx, rx) = mpsc::channel();
            let watcher = ProjectWatcher::create(
                tree.root.clone(),
                Vec::new(),
                tx,
                Arc::new(RwLock::new(None)),
                Arc::new(AtomicU64::new(1)),
            )
            .unwrap();
            let repair = watcher.request_watch_repair();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !repair.is_complete() {
                assert!(Instant::now() < deadline, "repair never acknowledged");
                thread::sleep(Duration::from_millis(5));
            }
            // The backend reports the files it found before it passes a cookie on.
            let cookie = tree.root.join(".aft-cookie-1-uncovered");
            std::fs::write(&cookie, "").unwrap();
            loop {
                let event = rx
                    .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                    .unwrap()
                    .unwrap();
                assert!(
                    !event
                        .paths
                        .iter()
                        .any(|path| path.starts_with(&tree.hidden)),
                    "{mode:o}: {event:?}"
                );
                if event.paths.contains(&cookie) {
                    break;
                }
            }
            assert!(!tree.complete());
        }
    }

    #[test]
    fn a_refusal_that_names_no_path_concerns_only_its_directory() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let refused = root.join("refused");
        let (tx, rx) = mpsc::channel();
        let mut refuse = true;
        let watcher = ProjectWatcher::create_with_watch(
            root.clone(),
            Vec::new(),
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
            move |watcher, path| {
                watcher.watch(path, RecursiveMode::NonRecursive)?;
                // `notify` looks at the directory after the system accepted the
                // watch, and its error for that look has no path.
                if path.ends_with("refused") && std::mem::take(&mut refuse) {
                    return Err(notify::Error::io(std::io::Error::from_raw_os_error(
                        libc::EACCES,
                    )));
                }
                Ok(())
            },
        )
        .unwrap();
        std::fs::create_dir(&refused).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        let error = loop {
            let event = rx.recv_timeout(deadline.saturating_duration_since(Instant::now()));
            if let Err(error) = event.expect("the refusal was not reported") {
                break error;
            }
        };
        assert_eq!(error.paths, std::slice::from_ref(&refused));

        let marker = root.join("marker");
        std::fs::write(&marker, "").unwrap();
        wait_for_path(&marker, &rx);
        touch(&refused);
        let later = refused.join("later.rs");
        let deadline = Instant::now() + Duration::from_secs(30);
        while watcher.watched_directory_count() != 2 {
            assert!(Instant::now() < deadline, "the directory was not watched");
            thread::sleep(Duration::from_millis(5));
        }
        std::fs::write(&later, "").unwrap();
        wait_for_path(&later, &rx);
    }

    /// Sets both times. The system reports a new modification time alone as
    /// changed contents, not as changed metadata.
    fn touch(directory: &Path) {
        let now = std::time::SystemTime::now();
        let times = std::fs::FileTimes::new();
        std::fs::File::open(directory)
            .unwrap()
            .set_times(times.set_accessed(now).set_modified(now))
            .unwrap();
    }

    /// The events up to the one that names `last`.
    fn events_before(last: &Path, rx: &mpsc::Receiver<notify::Result<Event>>) -> Vec<Event> {
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut events = Vec::new();
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap()
                .unwrap();
            if event.paths.iter().any(|path| path == last) {
                return events;
            }
            events.push(event);
        }
    }

    #[test]
    fn a_directory_that_stays_uncovered_asks_for_no_rescan() {
        for mode in [0o000, 0o400] {
            let Some(tree) = HiddenTree::new(0o700) else {
                return;
            };
            // More files than one arrival lists.
            for i in 0..=NEW_DIRECTORY_FILE_CAP {
                std::fs::write(tree.hidden.join(format!("{i}.rs")), "").unwrap();
            }
            tree.set_mode(mode);
            let (tx, rx) = mpsc::channel();
            let watcher = ProjectWatcher::create(
                tree.root.clone(),
                Vec::new(),
                tx,
                Arc::new(RwLock::new(None)),
                Arc::new(AtomicU64::new(1)),
            )
            .unwrap();
            let no_rescan = |step: &str, marker: &str| {
                let marker = tree.root.join(marker);
                std::fs::write(&marker, "").unwrap();
                for event in events_before(&marker, &rx) {
                    let arrival =
                        event.info() == Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO);
                    assert!(
                        !event.need_rescan() && !arrival,
                        "{step}, {mode:o}: {event:?}"
                    );
                }
            };
            touch(&tree.root);
            no_rescan("a new time on the root", "first");

            let repair = watcher.request_watch_repair();
            let deadline = Instant::now() + Duration::from_secs(30);
            while !repair.is_complete() {
                assert!(Instant::now() < deadline, "repair never acknowledged");
                thread::sleep(Duration::from_millis(5));
            }
            no_rescan("a rebuild", "second");
            assert!(!tree.complete());

            // Only the recovered directory arrives, not the root.
            tree.set_mode(0o700);
            tree.wait_until_complete();
            let marker = tree.root.join("third");
            std::fs::write(&marker, "").unwrap();
            let arrivals = events_before(&marker, &rx)
                .into_iter()
                .filter(|event| event.info() == Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO))
                .flat_map(|event| event.paths)
                .collect::<Vec<_>>();
            assert_eq!(arrivals, std::slice::from_ref(&tree.hidden), "{mode:o}");
        }
    }

    #[test]
    fn a_refused_directory_that_becomes_ignored_no_longer_counts() {
        let Some(tree) = HiddenTree::new(0o000) else {
            return;
        };
        let matcher = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(1));
        let (tx, _rx) = mpsc::channel();
        let _watcher = ProjectWatcher::create(
            tree.root.clone(),
            Vec::new(),
            tx,
            matcher.clone(),
            generation.clone(),
        )
        .unwrap();
        assert!(!tree.complete());
        let mut builder = GitignoreBuilder::new(&tree.root);
        builder.add_line(None, "hidden/").unwrap();
        *matcher.write().unwrap() = Some(Arc::new(builder.build().unwrap().into()));
        generation.fetch_add(1, Ordering::Release);
        tree.counters.wake_for_matcher(&generation);
        tree.wait_until_complete();
    }

    #[test]
    fn a_directory_that_closes_during_a_rebuild_goes_on_the_list() {
        #[derive(Clone, Copy, Debug, PartialEq)]
        enum Closes {
            BeforeTheCheck,
            BeforeTheApply,
            /// Then the parent of `deep` was in reach at its own turn, but is
            /// not at the turn of `deep`.
            DuringTheApply,
        }
        use Closes::*;
        for closes in [BeforeTheCheck, BeforeTheApply, DuringTheApply] {
            for repairing in [false, true] {
                let Some(tree) = HiddenTree::new(0o700) else {
                    return;
                };
                let deep = tree.nested.join("deep");
                std::fs::create_dir(&deep).unwrap();
                let matcher: SharedGitignore = Arc::new(RwLock::new(None));
                let boundary =
                    crate::watcher_filter::WatcherWalkBoundary::for_root(&tree.root).unwrap();
                let walked = collect_watch_directories(&boundary, &matcher, &[]);
                // `deep` is new for the watcher. The others are watched.
                let mut watched = collect_watch_directories(&boundary, &matcher, &[]);
                watched.remove(&deep);
                let uncovered = Uncovered::default();
                if closes == BeforeTheCheck {
                    tree.set_mode(0o400);
                }
                let desired = desired_watch_directories(
                    walked,
                    &watched,
                    &matcher,
                    &[],
                    &tree.root,
                    repairing,
                    &mut uncovered.borrow_mut(),
                );
                if closes == BeforeTheApply {
                    tree.set_mode(0o400);
                }
                reconcile_watch_directories(
                    &tree.root,
                    &mut watched,
                    desired,
                    &BTreeSet::new(),
                    &uncovered,
                    repairing.then_some((&boundary, &matcher, &[])),
                    |directory, install| {
                        if closes == DuringTheApply && directory == tree.nested {
                            tree.set_mode(0o400);
                        }
                        Ok(install)
                    },
                )
                .unwrap();
                let case = format!("{closes:?} repairing={repairing}");
                assert!(!watched.contains_key(&deep), "{case}");
                // An event for `hidden` starts the retry.
                assert_eq!(
                    *uncovered.borrow(),
                    BTreeSet::from([tree.hidden.clone()]),
                    "{case}"
                );
                tree.set_mode(0o700);
                watch_new_tree(
                    &tree.hidden,
                    &boundary,
                    &matcher,
                    &[],
                    &mut watched,
                    &uncovered,
                    None,
                    |_| Ok(true),
                )
                .unwrap();
                assert!(watched.contains_key(&deep), "{case}");
                assert_eq!(uncovered.into_inner(), BTreeSet::new(), "{case}");
            }
        }
    }

    #[test]
    fn a_listed_directory_that_is_gone_or_replaced_leaves_the_list() {
        for replaced in [false, true] {
            let temp = tempfile::tempdir().unwrap();
            let root = temp.path().canonicalize().unwrap();
            let listed = root.join("listed");
            if replaced {
                std::fs::write(&listed, "").unwrap();
            }
            // The second one was below the first one.
            let paths = [listed.clone(), listed.join("nested")];
            let uncovered = Uncovered::new(paths.iter().cloned().collect());
            for path in &paths {
                watch_new_tree(
                    path,
                    &crate::watcher_filter::WatcherWalkBoundary::for_root(&root).unwrap(),
                    &Arc::new(RwLock::new(None)),
                    &[],
                    &mut DirectoryWatches::new(),
                    &uncovered,
                    None,
                    |_| panic!("watched a path that is not a directory"),
                )
                .unwrap();
            }
            assert_eq!(uncovered.into_inner(), BTreeSet::new(), "{replaced}");
        }
    }

    #[test]
    fn watch_limit_error_remains_fatal() {
        let root = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create_with_watch(
            canonical_root.clone(),
            Vec::new(),
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
            move |watcher, path| {
                if path.ends_with("limit") {
                    return Err(notify::Error::io(std::io::Error::from_raw_os_error(
                        libc::ENOSPC,
                    )));
                }
                watcher.watch(path, RecursiveMode::NonRecursive)
            },
        )
        .unwrap();
        std::fs::create_dir(canonical_root.join("limit")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("fatal watcher error")
            {
                Err(error) => {
                    assert!(
                        matches!(error.kind, ErrorKind::Io(ref io) if io.raw_os_error() == Some(libc::ENOSPC))
                    );
                    break;
                }
                Ok(_) => {}
            }
        }
        assert_eq!(
            crate::watcher_backend::counters::watcher_counters_for_root(&canonical_root)
                .snapshot()
                .watch_lost_races_total,
            0
        );
        drop(watcher);
    }

    #[test]
    fn issue645_inotify_nested_git_churn_never_reaches_drain() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        for name in ["service-a", "service-b"] {
            let repo = root.join(name);
            std::fs::create_dir(&repo).unwrap();
            assert!(std::process::Command::new("git")
                .args(["init", "--quiet"])
                .arg(&repo)
                .status()
                .unwrap()
                .success());
        }
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
        )
        .unwrap();
        assert_eq!(
            watcher.watched_directory_count(),
            3,
            "metadata trees must have no inotify watches"
        );
        for name in ["service-a", "service-b"] {
            let churn = root.join(name).join(".git/worktrees/linked");
            std::fs::create_dir_all(&churn).unwrap();
            for index in 0..64 {
                std::fs::write(churn.join(format!("entry-{index}")), "churn").unwrap();
            }
            std::fs::remove_dir_all(churn).unwrap();
        }
        let source = root.join("service-a/source.rs");
        std::fs::write(&source, "fn visible() {}\n").unwrap();
        let mut saw_source = false;
        let deadline = Instant::now() + Duration::from_secs(1);
        while let Ok(event) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            let event = event.unwrap();
            assert!(
                !event
                    .paths
                    .iter()
                    .any(|path| path.components().any(|part| part.as_os_str() == ".git")),
                "git churn reached drain: {event:?}"
            );
            saw_source |= event.paths.contains(&source);
        }
        assert!(saw_source, "positive source-event control must reach drain");
    }

    #[test]
    fn inotify_walk_does_not_watch_ignored_subtrees() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join("target/nested")).unwrap();
        std::fs::create_dir(root.path().join("src")).unwrap();
        std::fs::write(root.path().join(".gitignore"), "target/\n").unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.path().join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let generation = Arc::new(AtomicU64::new(1));
        let (tx, _rx) = mpsc::channel();

        let watcher =
            ProjectWatcher::create(canonical_root, Vec::new(), tx, matcher, generation).unwrap();

        assert_eq!(watcher.watched_directory_count(), 2);
    }

    // The matcher bump here can land before the backend thread executes its
    // first instruction (it did on a loaded Linux CI runner). The watch set
    // must still be rebuilt, which is why `create` captures the generation
    // alongside the initial walk instead of on the thread.
    #[test]
    fn inotify_rebuild_adjusts_existing_watches() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("generated")).unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let generation = Arc::new(AtomicU64::new(1));
        let (tx, _rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            canonical_root.clone(),
            Vec::new(),
            tx,
            Arc::clone(&matcher),
            Arc::clone(&generation),
        )
        .unwrap();
        assert_eq!(watcher.watched_directory_count(), 2);

        std::fs::write(root.path().join(".gitignore"), "generated/\n").unwrap();
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.path().join(".gitignore"));
        *matcher.write().unwrap() = Some(Arc::new(builder.build().unwrap().into()));
        generation.fetch_add(1, Ordering::Release);
        super::super::counters::watcher_counters_for_root(&canonical_root)
            .wake_for_matcher(&generation);

        let deadline = Instant::now() + Duration::from_secs(30);
        while watcher.watched_directory_count() != 1 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(watcher.watched_directory_count(), 1);
    }

    #[test]
    fn inotify_skips_ignored_directory_created_after_bind() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "target/\n").unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.path().join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let generation = Arc::new(AtomicU64::new(1));
        let (tx, _rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            canonical_root.clone(),
            Vec::new(),
            tx,
            Arc::clone(&matcher),
            generation,
        )
        .unwrap();
        assert_eq!(watcher.watched_directory_count(), 1);

        std::fs::create_dir(root.path().join("target")).unwrap();
        std::fs::create_dir(root.path().join("target/not-watched")).unwrap();
        std::fs::create_dir(root.path().join("new-source")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while watcher.watched_directory_count() != 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }

        assert_eq!(watcher.watched_directory_count(), 2);
    }

    #[test]
    fn symlink_replaced_by_source_directory_reports_later_edits() {
        let root = tempfile::tempdir().unwrap();
        let external = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(root.path()).unwrap();
        let foo = root.join("foo");
        std::os::unix::fs::symlink(external.path(), &foo).unwrap();
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
        )
        .unwrap();
        assert_eq!(watcher.watched_directory_count(), 1);

        std::fs::remove_file(&foo).unwrap();
        std::fs::create_dir(&foo).unwrap();
        let source = foo.join("source.rs");
        std::fs::write(&source, "pub fn before() {}\n").unwrap();
        wait_for_event(&rx, "replacement directory creation", |event| {
            event.kind == EventKind::Create(CreateKind::Folder) && event.paths.contains(&foo)
        });
        // A write racing the directory's watch installation may already have
        // queued a data event. Drain it before checking the later edit.
        while let Ok(event) = rx.recv_timeout(Duration::from_millis(200)) {
            event.expect("backend should remain available");
        }
        std::fs::write(&source, "pub fn after() {}\n").unwrap();
        wait_for_event(&rx, "later edit inside replacement directory", |event| {
            matches!(event.kind, EventKind::Modify(ModifyKind::Data(_)))
                && event.paths.contains(&source)
        });
        assert_eq!(watcher.watched_directory_count(), 2);
    }

    #[test]
    fn symlink_replaced_by_symlink_stays_excluded_and_unopened() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        std::fs::create_dir(second.path().join("nested")).unwrap();
        let foo = root.join("foo");
        std::os::unix::fs::symlink(first.path(), &foo).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let selected = crate::watcher_filter::derive_excluded_subtrees(&root, &matcher, None);
        let mut state = crate::watcher_filter::WatcherExclusionPaths::new(&root, &selected);
        assert_eq!(state.paths(), vec![foo.clone()]);
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            tx,
            matcher.clone(),
            Arc::new(AtomicU64::new(1)),
        )
        .unwrap();

        std::fs::remove_file(&foo).unwrap();
        std::os::unix::fs::symlink(second.path(), &foo).unwrap();
        assert_external_replacement_unopened(&root, &foo, &matcher, &mut state);
        wait_for_external_replacement(&root, &foo, &rx, &watcher);
    }

    #[test]
    fn source_directory_replaced_by_symlink_becomes_excluded_and_unopened() {
        let temp = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        let external = tempfile::tempdir().unwrap();
        std::fs::create_dir(external.path().join("nested")).unwrap();
        let foo = root.join("foo");
        std::fs::create_dir(&foo).unwrap();
        let matcher = Arc::new(RwLock::new(None));
        let selected = crate::watcher_filter::derive_excluded_subtrees(&root, &matcher, None);
        let mut state = crate::watcher_filter::WatcherExclusionPaths::new(&root, &selected);
        assert!(state.paths().is_empty());
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            tx,
            matcher.clone(),
            Arc::new(AtomicU64::new(1)),
        )
        .unwrap();
        assert_eq!(watcher.watched_directory_count(), 2);

        std::fs::remove_dir(&foo).unwrap();
        std::os::unix::fs::symlink(external.path(), &foo).unwrap();
        assert_external_replacement_unopened(&root, &foo, &matcher, &mut state);
        wait_for_external_replacement(&root, &foo, &rx, &watcher);
    }

    fn wait_for_external_replacement(
        root: &Path,
        foo: &Path,
        rx: &mpsc::Receiver<notify::Result<Event>>,
        watcher: &ProjectWatcher,
    ) {
        wait_for_event(rx, "replacement symlink creation", |event| {
            matches!(event.kind, EventKind::Create(_)) && event.paths.iter().any(|path| path == foo)
        });
        assert_eq!(watcher.watched_directory_count(), 1);
        assert!(
            crate::watcher_backend::counters::watcher_counters_for_root(root)
                .backend_exclusions()
                .paths
                .contains(&foo.to_path_buf())
        );
    }

    fn assert_external_replacement_unopened(
        root: &Path,
        foo: &Path,
        matcher: &SharedGitignore,
        state: &mut crate::watcher_filter::WatcherExclusionPaths,
    ) {
        crate::watcher_filter::EXCLUSION_TEST_OPENS.with(|opens| opens.borrow_mut().clear());
        state.refresh_touched(&[foo.to_path_buf()]);
        assert_eq!(state.paths(), vec![foo.to_path_buf()]);
        let initial = collect_watch_directories(state.boundary().unwrap(), matcher, &state.paths())
            .into_keys()
            .collect::<BTreeSet<_>>();
        let (_, added, files) = walk_new_tree(
            root,
            matcher,
            &state.paths(),
            100,
            Instant::now() + Duration::from_secs(1),
            |_| {},
        );
        assert_eq!(initial, BTreeSet::from([root.to_path_buf()]));
        assert_eq!(added, initial);
        assert!(files.files.is_empty());
        crate::watcher_filter::EXCLUSION_TEST_OPENS.with(|opens| {
            let opens = opens.borrow();
            assert!(opens.iter().any(|path| path == root));
            assert!(
                !opens.iter().any(|path| path.starts_with(foo)),
                "replacement symlink must not be opened: {opens:?}"
            );
        });
    }

    fn wait_for_event(
        rx: &mpsc::Receiver<notify::Result<Event>>,
        description: &str,
        matches: impl Fn(&Event) -> bool,
    ) {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .unwrap_or_else(|_| panic!("never reported: {description}"))
                .expect("backend should remain available");
            if matches(&event) {
                return;
            }
        }
    }

    /// Waits until events have named each of `expected`.
    fn wait_for_paths(rx: &mpsc::Receiver<notify::Result<Event>>, expected: &[PathBuf]) {
        let mut missing = expected.iter().cloned().collect::<BTreeSet<_>>();
        let deadline = Instant::now() + Duration::from_secs(15);
        while !missing.is_empty() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let event = rx
                .recv_timeout(remaining)
                .unwrap_or_else(|_| panic!("never reported: {missing:?}"))
                .expect("backend should remain available");
            for path in &event.paths {
                missing.remove(path);
            }
        }
    }

    /// A directory created and filled straight away, before its watch can be
    /// added, still has its files reported: a checkout or a code generator
    /// does exactly this. Nested new directories are covered.
    ///
    /// Ignored files are not checked here. The backend forwards the kernel's
    /// own events unfiltered (the watcher filter downstream applies the ignore
    /// rules), so a write that lands after a watch is installed can name an
    /// ignored file legitimately. That the listing itself skips ignored files
    /// is checked by `new_directory_listing_skips_ignored_files`.
    #[test]
    fn files_written_into_a_new_directory_before_its_watch_are_reported() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "*.log\n").unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.path().join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let (tx, rx) = mpsc::channel();
        let _watcher = ProjectWatcher::create(
            canonical_root.clone(),
            Vec::new(),
            tx,
            matcher,
            Arc::new(AtomicU64::new(1)),
        )
        .unwrap();

        let fresh = canonical_root.join("fresh");
        std::fs::create_dir_all(fresh.join("nested/deeper")).unwrap();
        let top = fresh.join("top.rs");
        let deep = fresh.join("nested/deeper/deep.rs");
        std::fs::write(&top, "pub fn top() {}\n").unwrap();
        std::fs::write(&deep, "pub fn deep() {}\n").unwrap();
        std::fs::write(fresh.join("build.log"), "noise\n").unwrap();

        wait_for_paths(&rx, &[top, deep]);
    }

    /// Runs [`watch_new_tree`] for `root` with a watch that always succeeds
    /// and calls `on_watch` with each directory as it is watched.
    fn walk_new_tree(
        root: &Path,
        matcher: &SharedGitignore,
        exclusions: &[PathBuf],
        cap: usize,
        deadline: Instant,
        mut on_watch: impl FnMut(&Path),
    ) -> (
        NewDirectoryScan,
        BTreeSet<PathBuf>,
        PendingNewDirectoryFiles,
    ) {
        let mut watched = DirectoryWatches::new();
        let mut pending = PendingNewDirectoryFiles::default();
        let scan = watch_new_tree(
            root,
            &crate::watcher_filter::WatcherWalkBoundary::for_root(root).unwrap(),
            matcher,
            exclusions,
            &mut watched,
            &Uncovered::default(),
            Some(FileReport {
                pending: &mut pending,
                cap,
                deadline,
            }),
            |directory| {
                on_watch(directory);
                Ok(true)
            },
        )
        .expect("walk new tree");
        (scan, watched.into_keys().collect(), pending)
    }

    #[test]
    fn new_tree_walk_neither_watches_nor_lists_marker_folders() {
        let temp = tempfile::tempdir().unwrap();
        let canonical_root = std::fs::canonicalize(temp.path()).unwrap();
        let fresh = canonical_root.join("fresh");
        let marker_dir = fresh.join(".aft-cookie-123-nonce");
        let flush_dir = fresh.join(".aft-flush-123-45");
        std::fs::create_dir_all(&marker_dir).unwrap();
        std::fs::create_dir_all(&flush_dir).unwrap();
        std::fs::write(marker_dir.join("trap.rs"), "pub fn trap() {}\n").unwrap();
        std::fs::write(flush_dir.join("trap2.rs"), "pub fn trap2() {}\n").unwrap();
        let kept = fresh.join("src/lib.rs");
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        std::fs::write(&kept, "pub fn kept() {}\n").unwrap();
        let matcher: SharedGitignore = Arc::new(RwLock::new(None));

        let (scan, watched, pending) = walk_new_tree(
            &fresh,
            &matcher,
            &[],
            NEW_DIRECTORY_FILE_CAP,
            Instant::now() + Duration::from_secs(5),
            |_| {},
        );
        assert_eq!(scan, NewDirectoryScan::Complete);
        assert!(!watched.contains(&marker_dir), "{watched:?}");
        assert!(!watched.contains(&flush_dir), "{watched:?}");
        assert!(watched.contains(&fresh));
        assert!(watched.contains(&fresh.join("src")));
        assert!(pending.files.contains(&kept), "{:?}", pending.files);
        assert_eq!(pending.files.len(), 1, "marker contents are never listed");

        let boundary =
            crate::watcher_filter::WatcherWalkBoundary::for_root(&canonical_root).unwrap();
        let collected = collect_watch_directories(&boundary, &matcher, &[]);
        assert!(collected.contains_key(&fresh.join("src")));
        assert!(!collected
            .keys()
            .any(|path| crate::watcher_markers::is_marker_path(path)));
    }

    #[test]
    fn inotify_marker_folder_create_is_not_walked_or_watched_and_beside_file_is_reported() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let (tx, rx) = mpsc::channel();
        let watcher = ProjectWatcher::create(
            root.clone(),
            Vec::new(),
            tx,
            Arc::new(RwLock::new(None)),
            Arc::new(AtomicU64::new(1)),
        )
        .unwrap();
        let watched_before = watcher.watched_directory_count();
        let marker = root.join(".aft-cookie-123-live");
        std::fs::create_dir(&marker).unwrap();
        let beside = root.join("beside-marker.rs");
        std::fs::write(&beside, "pub fn beside() {}\n").unwrap();

        let deadline = Instant::now() + Duration::from_secs(15);
        let mut saw_marker = false;
        let mut saw_beside = false;
        while (!saw_marker || !saw_beside) && Instant::now() < deadline {
            let event = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .expect("events arrive")
                .unwrap();
            for path in &event.paths {
                if path == &marker {
                    saw_marker = true;
                    assert!(
                        !event.need_rescan(),
                        "marker event never rescans: {event:?}"
                    );
                    assert_ne!(
                        event.info(),
                        Some(crate::watcher_filter::DIRECTORY_ARRIVAL_INFO),
                        "marker folder is never a directory arrival: {event:?}"
                    );
                }
                if path == &beside {
                    saw_beside = true;
                }
            }
        }
        assert!(saw_marker, "marker creation reached backend stream");
        assert!(saw_beside, "file beside marker is still reported");
        assert_eq!(
            watcher.watched_directory_count(),
            watched_before,
            "marker folder was not watched"
        );
    }

    #[test]
    fn new_directory_listing_skips_ignored_files() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(".gitignore"), "*.log\n").unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.path().join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let fresh = canonical_root.join("fresh");
        let excluded = fresh.join("excluded");
        std::fs::create_dir_all(&excluded).unwrap();
        let kept = fresh.join("kept.rs");
        std::fs::write(&kept, "").unwrap();
        std::fs::write(fresh.join("build.log"), "").unwrap();
        std::fs::write(excluded.join("skipped.rs"), "").unwrap();

        let (scan, watched, mut pending) = walk_new_tree(
            &fresh,
            &matcher,
            std::slice::from_ref(&excluded),
            NEW_DIRECTORY_FILE_CAP,
            Instant::now() + Duration::from_secs(5),
            |_| {},
        );
        assert_eq!(scan, NewDirectoryScan::Complete);
        assert_eq!(watched, BTreeSet::from([fresh]));
        assert_eq!(pending.take_event().paths, vec![kept]);
    }

    /// A subdirectory created after its parent's watch is installed but
    /// before the parent is read must still be watched and listed. Reading
    /// first and watching afterwards leaves it neither seen by the read nor
    /// announced by the kernel.
    #[test]
    fn new_tree_watches_each_directory_before_reading_it() {
        let root = tempfile::tempdir().unwrap();
        let fresh = std::fs::canonicalize(root.path()).unwrap().join("fresh");
        std::fs::create_dir(&fresh).unwrap();
        let late_dir = fresh.join("late");
        let late_file = late_dir.join("late.rs");
        let (scan, watched, mut pending) = walk_new_tree(
            &fresh,
            &Arc::new(RwLock::new(None)),
            &[],
            NEW_DIRECTORY_FILE_CAP,
            Instant::now() + Duration::from_secs(5),
            |directory| {
                // Lands between this directory's watch and its read.
                if directory == fresh {
                    std::fs::create_dir(&late_dir).unwrap();
                    std::fs::write(&late_file, "").unwrap();
                }
            },
        );
        assert_eq!(scan, NewDirectoryScan::Complete);
        assert!(watched.contains(&late_dir), "{watched:?}");
        assert_eq!(pending.take_event().paths, vec![late_file]);
    }

    #[test]
    fn inotify_directory_arrival_does_not_swallow_file_renames() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().join("directory");
        let file = temp.path().join("file.rs");
        std::fs::create_dir(&directory).unwrap();
        std::fs::write(&file, b"source").unwrap();
        assert!(is_directory_arrival(
            &Event::new(EventKind::Create(CreateKind::Folder))
                .add_path(temp.path().join("already-gone"))
        ));
        assert!(is_directory_arrival(
            &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::To)))
                .add_path(directory.clone())
        ));
        assert!(!is_directory_arrival(
            &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::From)))
                .add_path(directory.clone())
        ));
        assert!(!is_directory_arrival(
            &Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
                .add_path(directory)
                .add_path(file)
        ));
    }

    #[test]
    fn new_directory_listing_stops_at_its_file_cap_and_deadline() {
        let root = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(root.path()).unwrap();
        std::fs::create_dir(canonical.join("nested")).unwrap();
        for index in 0..3 {
            std::fs::write(canonical.join(format!("{index}.rs")), "").unwrap();
        }
        let matcher: SharedGitignore = Arc::new(RwLock::new(None));
        let (scan, watched, _) = walk_new_tree(
            &canonical,
            &matcher,
            &[],
            2,
            Instant::now() + Duration::from_secs(5),
            |_| {},
        );
        assert_eq!(scan, NewDirectoryScan::Bounded);
        assert_eq!(
            watched.len(),
            2,
            "bounded listing still watches every directory"
        );
        let (scan, _, _) = walk_new_tree(&canonical, &matcher, &[], 2, Instant::now(), |_| {});
        assert_eq!(
            scan,
            NewDirectoryScan::Bounded,
            "an expired deadline stops the listing"
        );
    }

    #[test]
    fn kernel_events_replace_listed_paths() {
        let root = tempfile::tempdir().unwrap();
        let canonical = std::fs::canonicalize(root.path()).unwrap();
        let reported = canonical.join("reported.rs");
        let quiet = canonical.join("quiet.rs");
        std::fs::write(&reported, "").unwrap();
        std::fs::write(&quiet, "").unwrap();
        let (scan, _, mut pending) = walk_new_tree(
            &canonical,
            &Arc::new(RwLock::new(None)),
            &[],
            NEW_DIRECTORY_FILE_CAP,
            Instant::now() + Duration::from_secs(5),
            |_| {},
        );
        assert_eq!(scan, NewDirectoryScan::Complete);
        pending.forget(std::slice::from_ref(&reported));
        let event = pending.take_event();
        assert_eq!(event.paths, vec![quiet]);
        assert!(!pending.due());
    }

    #[test]
    fn inotify_adds_only_new_nonignored_directories() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("target")).unwrap();
        std::fs::write(root.path().join(".gitignore"), "target/\n").unwrap();
        let canonical_root = std::fs::canonicalize(root.path()).unwrap();
        let mut builder = GitignoreBuilder::new(&canonical_root);
        builder.add(root.path().join(".gitignore"));
        let matcher = Arc::new(RwLock::new(Some(Arc::new(builder.build().unwrap().into()))));
        let generation = Arc::new(AtomicU64::new(1));
        let (tx, _rx) = mpsc::channel();
        let watcher =
            ProjectWatcher::create(canonical_root, Vec::new(), tx, matcher, generation).unwrap();

        std::fs::create_dir(root.path().join("new-source")).unwrap();
        std::fs::create_dir(root.path().join("target/not-watched")).unwrap();
        let deadline = Instant::now() + Duration::from_secs(30);
        while watcher.watched_directory_count() != 2 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(watcher.watched_directory_count(), 2);
    }
}

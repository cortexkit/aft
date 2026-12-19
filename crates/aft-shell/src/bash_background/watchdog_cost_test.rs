use super::super::persistence::{work_counts, write_task_at};
use super::*;

use super::test_support::watchdog_fixture as fixture;
#[path = "store_sweeps_test.rs"]
mod store_sweeps;

thread_local! {
    static TERMINAL_IMAGE_ATTEMPTS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(super) fn record_terminal_image_attempt() {
    TERMINAL_IMAGE_ATTEMPTS.with(|attempts| attempts.set(attempts.get() + 1));
}

#[test]
fn watchdog_cost_retirement_settles_terminal_scratch_once() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (mut metadata, paths) = fixture(storage.path(), "session", true, 0);
    metadata.sandbox_temp_dir = Some(storage.path().join("scratch"));
    fs::create_dir(metadata.sandbox_temp_dir.as_ref().unwrap()).unwrap();
    write_task_at(
        &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
        &metadata,
    )
    .unwrap();
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    let task = registry.task(&paths.task_id).unwrap();
    registry
        .inner
        .watchdog_tasks
        .lock()
        .unwrap()
        .insert(task.task_id.clone(), task.clone());

    TERMINAL_IMAGE_ATTEMPTS.set(0);
    super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut HashMap::new());
    assert_eq!(TERMINAL_IMAGE_ATTEMPTS.get(), 1);
    assert!(registry.running_tasks().is_empty());
    let saved = super::super::persistence::read_task(&paths.json).unwrap();
    assert!(saved.sandbox_temp_delete_at.is_some());
}

#[cfg(unix)]
#[test]
fn watchdog_cost_unchanged_undelivered_tasks_skip_saved_image_probes() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    const TASKS: usize = 16;
    for _ in 0..TASKS {
        fixture(storage.path(), "history", false, 2);
    }
    assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    work_counts::reset();
    assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    let counts = work_counts::get();
    assert_eq!(counts.metadata_reads, 0);
    assert!(
        counts.stats <= 2 * TASKS + 2,
        "warm GC repeated image path probes: {counts:?}"
    );
}

#[test]
fn watchdog_cost_saved_image_probe_resumes_after_memo_expires() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (_, paths) = fixture(storage.path(), "history", false, 2);
    let now = SystemTime::now();
    let sweep = |elapsed| {
        assert_eq!(
            registry
                .gc_persisted_with_clock(storage.path(), || now + elapsed, true)
                .unwrap(),
            0
        );
    };
    // The first pass establishes the terminal verdict; the second confirms
    // absence after the verdict's metadata identity has been validated.
    sweep(Duration::ZERO);
    sweep(Duration::ZERO);
    let image = paths.io_dir.join(crate::pinned_executable::TASK_IMAGE_DIR);
    fs::create_dir(&image).unwrap();
    fs::write(image.join("launcher"), b"orphaned image").unwrap();
    sweep(Duration::from_secs(30));
    assert!(image.is_dir());
    sweep(Duration::from_secs(60 * 60));
    assert!(!image.exists());
    assert!(paths.json.is_file() && paths.stdout.is_file());
}

#[test]
fn watchdog_cost_gc_teardown_does_not_enumerate_or_resolve_sibling_history() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    for _ in 0..300 {
        fixture(storage.path(), "history", true, 2);
    }
    work_counts::reset();
    let deleted = registry.maybe_gc_persisted(storage.path()).unwrap();
    let counts = work_counts::get();
    assert!(deleted > 0);
    assert!(deleted <= super::super::gc_cursor::GC_ENTRY_BUDGET);
    assert!(counts.gc_entries <= super::super::gc_cursor::GC_ENTRY_BUDGET);
    assert!(
        counts.gc_teardown_directory_entries <= deleted * 8,
        "teardown enumerated saved siblings instead of only the selected bundles: {counts:?}"
    );
    assert!(
        counts.gc_teardown_metadata_reads <= deleted,
        "teardown re-resolved metadata already pinned by GC: {counts:?}"
    );
}

#[test]
fn watchdog_cost_idle_cleanup_does_not_lock_retained_history() {
    let registry = BgTaskRegistry::default();
    // No queued candidate needs the task map. Holding it must not delay cleanup.
    let held = registry.inner.tasks.lock().unwrap();
    let worker_registry = registry.clone();
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        worker_registry.cleanup_finished(Duration::from_secs(24 * 60 * 60));
        tx.send(()).unwrap();
    });
    let completed = rx.recv_timeout(Duration::from_secs(30)).is_ok();
    drop(held);
    worker.join().unwrap();
    assert!(
        completed,
        "idle cleanup tried to rebuild the history indexes"
    );
}

fn metadata_persistence_running_task(storage: &Path, registry: &BgTaskRegistry) -> Arc<BgTask> {
    let (mut metadata, paths) = fixture(storage, "metadata-persistence", false, 0);
    metadata.status = BgTaskStatus::Running;
    metadata.mode = BgMode::Pty;
    metadata.finished_at = None;
    metadata.duration_ms = None;
    metadata.exit_code = None;
    metadata.notify_on_completion = false;
    write_task_at(
        &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
        &metadata,
    )
    .unwrap();
    registry
        .insert_rehydrated_task(metadata, paths.clone(), false)
        .unwrap();
    let task = registry.task(&paths.task_id).unwrap();
    task.lock_state().unwrap().child_exit_observed = true;
    // Completion delivery also saves a rendered output preview. Suppress that
    // separate write so these fixtures count only terminal-state persistence.
    task.terminal_notification.lock().unwrap().routed = true;
    task
}

#[test]
fn metadata_persistence_watchdog_tick_writes_only_changed_task() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let task = metadata_persistence_running_task(storage.path(), &registry);
    let mut awaiting_reader = HashMap::new();
    work_counts::reset();
    super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut awaiting_reader);
    assert_eq!(work_counts::get().metadata_writes, 0);

    // A persistence request with identical metadata must also be a no-op,
    // rather than relying only on the watchdog avoiding the request.
    {
        let mut db = DeferredDbWrites::new(&registry, &task);
        let state = task.lock_state().unwrap();
        registry
            .persist_task_locked(&task, &state.metadata, &mut db)
            .unwrap();
    }
    assert_eq!(work_counts::get().metadata_writes, 0);
    assert_eq!(work_counts::get().renames, 0);

    fs::write(&task.paths.exit, b"0\n").unwrap();
    super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut awaiting_reader);
    assert!(task.is_terminal());
    assert_eq!(work_counts::get().metadata_writes, 1);
    assert_eq!(work_counts::get().renames, 1);
    super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut awaiting_reader);
    assert_eq!(work_counts::get().metadata_writes, 1);
}

#[test]
fn metadata_persistence_concurrent_finalize_writes_once() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let task = metadata_persistence_running_task(storage.path(), &registry);
    let barrier = Arc::new(std::sync::Barrier::new(3));
    let threads: Vec<_> = (0..2)
        .map(|_| {
            let registry = registry.clone();
            let task = Arc::clone(&task);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                work_counts::reset();
                barrier.wait();
                registry
                    .finalize_from_marker(&task, ExitMarker::Code(0), None)
                    .unwrap();
                work_counts::get().metadata_writes
            })
        })
        .collect();
    barrier.wait();
    let writes: usize = threads
        .into_iter()
        .map(|thread| thread.join().unwrap())
        .sum();
    assert_eq!(writes, 1);
    work_counts::reset();
    registry
        .finalize_from_marker(&task, ExitMarker::Code(7), None)
        .unwrap();
    assert_eq!(work_counts::get().metadata_writes, 0);
    assert_eq!(task.lock_state().unwrap().metadata.exit_code, Some(0));
}

#[test]
fn persisted_task_gc_preserves_readable_tasks_when_the_storage_floor_refuses_them() {
    let storage = tempfile::tempdir().unwrap();
    let task_storage = storage.path().join("opencode");
    let registry = BgTaskRegistry::default();
    let tasks = [
        fixture(&task_storage, "session", true, 30),
        fixture(&task_storage, "session", false, 30),
    ];
    let files: Vec<_> = tasks
        .iter()
        .flat_map(|(_, paths)| [&paths.json, &paths.stdout, &paths.stderr, &paths.exit])
        .map(|path| {
            (
                path.clone(),
                fs::read(path).unwrap(),
                fs::metadata(path).unwrap().modified().unwrap(),
            )
        })
        .collect();
    let store = crate::persisted_format::PersistedStore::BashTask;
    crate::reader_floor::raise(storage.path(), &[(store, store.supported() + 1)]).unwrap();
    let refusals = crate::reader_floor::prepare(storage.path());
    let floor = refusals
        .into_iter()
        .find(|refusal| refusal.store == store)
        .expect("the real storage floor must refuse this build");
    assert_eq!(
        registry.maybe_gc_persisted(&task_storage).unwrap(),
        0,
        "GC must neither retire nor collect readable tasks under a newer floor"
    );
    for (path, bytes, modified) in files {
        assert_eq!(
            fs::read(&path).unwrap(),
            bytes,
            "task artifact changed: {}",
            path.display()
        );
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            modified,
            "task artifact was rewritten: {}",
            path.display()
        );
    }
    for (metadata, paths) in tasks {
        assert_eq!(
            crate::persisted_format::gate(
                store,
                &paths.json,
                &paths.json,
                Some(u64::from(metadata.schema_version))
            ),
            Err(floor.clone())
        );
        assert_eq!(
            crate::persisted_format::refusal_covering(store, &paths.json),
            Some(floor.clone())
        );
        let read = super::super::persistence::read_task(&paths.json).unwrap_err();
        assert_eq!(
            crate::persisted_format::UnsupportedPersistedFormat::from_io_error(&read),
            Some(&floor)
        );
    }
}

#[cfg(unix)]
#[test]
fn watchdog_cost_live_children_open_no_artifacts() {
    let storage = tempfile::tempdir().unwrap();
    let registries: Vec<_> = (0..30).map(|_| BgTaskRegistry::default()).collect();
    // Real directory-layout history, not a proxy counter for the task map.
    for index in 0..10_000 {
        let (metadata, paths) = fixture(storage.path(), &format!("root-{}", index % 30), true, 2);
        registries[index % 30]
            .insert_rehydrated_task(metadata, paths, true)
            .unwrap();
    }
    let mut tasks = Vec::new();
    for index in 0..40 {
        let child = std::process::Command::new("/bin/sleep")
            .arg("300")
            .spawn()
            .unwrap();
        let (mut metadata, paths) =
            fixture(storage.path(), &format!("root-{}", index % 30), false, 0);
        metadata.mark_running(child.id(), child.id() as i32);
        metadata.finished_at = None;
        metadata.duration_ms = None;
        write_task_at(
            &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
            &metadata,
        )
        .unwrap();
        let registry = &registries[index % 30];
        registry
            .insert_rehydrated_task(metadata, paths.clone(), false)
            .unwrap();
        let task = registry.task(&paths.task_id).unwrap();
        std::mem::swap(
            &mut task.state.lock().unwrap().runtime,
            &mut TaskRuntime::Piped(Some(child.into())),
        );
        tasks.push((index % 30, task));
    }
    work_counts::reset();
    for (root, task) in &tasks {
        registries[*root].poll_task(task).unwrap();
        registries[*root].reap_child(task);
    }
    let counts = work_counts::get();
    work_counts::reset();
    for registry in &registries {
        registry.cleanup_finished(Duration::from_secs(3600));
    }
    let cleanup = work_counts::get();
    let finished_remaining: usize = registries
        .iter()
        .map(|registry| registry.inner.tasks.lock().unwrap().len())
        .sum::<usize>()
        - 40;
    eprintln!(
        "one minute cleanup / 30 registries: {cleanup:?}; finished deleted={}",
        10_000 - finished_remaining
    );
    work_counts::reset();
    let gc_deleted = registries[0].maybe_gc_persisted(storage.path()).unwrap();
    let persisted_cleanup = work_counts::get();
    eprintln!("one minute shared persisted GC: {persisted_cleanup:?}; deleted={gc_deleted}");
    eprintln!("40 children / 30 registries / 10000 finished folders: per tick {counts:?}; per minute opens={} reads={} stats={}", counts.opens * 120, (counts.metadata_reads + counts.marker_reads) * 120, counts.stats * 120);
    for (_, task) in tasks {
        if let TaskRuntime::Piped(Some(mut child)) = std::mem::replace(
            &mut task.state.lock().unwrap().runtime,
            TaskRuntime::Piped(None),
        ) {
            child.kill().unwrap();
            child.wait().unwrap();
        }
    }
    assert_eq!(
        counts.opens, 0,
        "live child ticks reopened persisted artifacts"
    );
}

#[test]
fn watchdog_cost_cleanup_is_bounded_and_makes_progress() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    for _ in 0..300 {
        let (metadata, paths) = fixture(storage.path(), "session", true, 2);
        registry
            .insert_rehydrated_task(metadata, paths.clone(), true)
            .unwrap();
        *registry
            .task(&paths.task_id)
            .unwrap()
            .terminal_at
            .lock()
            .unwrap() = Some(Instant::now() - Duration::from_secs(7200));
    }
    registry.cleanup_finished(Duration::from_secs(3600));
    let remaining = registry.inner.tasks.lock().unwrap().len();
    assert!(
        remaining >= 172,
        "one cleanup scanned/deleted all history: {remaining} remain"
    );
    for _ in 0..6 {
        registry.cleanup_finished(Duration::from_secs(3600));
    }
    assert!(
        registry.inner.tasks.lock().unwrap().is_empty(),
        "cursor starved later entries"
    );
}

#[test]
fn watchdog_cost_persisted_gc_is_bounded_at_directory_iterator() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut paths = Vec::new();
    for _ in 0..600 {
        paths.push(fixture(storage.path(), "session", true, 2).1);
    }
    work_counts::reset();
    registry.maybe_gc_persisted(storage.path()).unwrap();
    let counts = work_counts::get();
    eprintln!("persisted GC first pass: {counts:?}");
    assert!(
        counts.gc_entries <= 128,
        "GC eagerly advanced the directory iterator: {} entries",
        counts.gc_entries
    );
    let remain = paths.iter().filter(|path| path.json.exists()).count();
    assert!(
        remain >= 472,
        "GC exhausted the directory before applying its budget: {remain}"
    );
    for _ in 0..12 {
        registry.maybe_gc_persisted(storage.path()).unwrap();
    }
    assert!(paths.iter().all(|path| !path.json.exists()));
}

/// Rewrites a fixture's metadata the way the daemon does (atomic replacement)
/// and backdates it past the modification grace.
fn rewrite_fixture(paths: &TaskPaths, update: impl FnOnce(&mut PersistedTask)) {
    let resolved = resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap();
    let mut metadata = read_task_at(&resolved).unwrap();
    update(&mut metadata);
    write_task_at(&resolved, &metadata).unwrap();
    filetime::set_file_mtime(
        &paths.json,
        filetime::FileTime::from_unix_time((unix_millis() / 1000) as i64 - 25 * 60 * 60, 0),
    )
    .unwrap();
}

/// A lap over a store where nothing is deletable must not be repeated on
/// every later lap: a task whose files are unchanged is skipped without
/// opening its folders or reading its metadata, and only the tasks that
/// changed are opened again.
#[test]
fn watchdog_cost_persisted_gc_reopens_only_changed_tasks() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut paths = Vec::new();
    for index in 0..300 {
        // Finished two days ago, result never delivered, worktree gone: kept
        // until delivered or seven days old.
        paths.push(fixture(storage.path(), &format!("session-{}", index % 3), false, 2).1);
    }
    // Three sessions of 100 tasks are 307 directory-iterator steps per lap,
    // three passes at 128 steps each; eight passes cover two whole laps.
    for _ in 0..8 {
        registry.maybe_gc_persisted(storage.path()).unwrap();
    }
    work_counts::reset();
    for _ in 0..8 {
        assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    }
    let unchanged = work_counts::get();
    eprintln!("8 passes over 300 unchanged undeletable tasks: {unchanged:?}");
    assert_eq!(
        unchanged.metadata_reads, 0,
        "unchanged undeletable tasks were reread on every lap: {unchanged:?}"
    );
    // The only opens left are the walk's own: the root and each session
    // folder once per lap (at most three laps begun in eight passes), plus
    // one attempt per pass to open the absent quarantine root.
    assert!(
        unchanged.opens <= 3 * 4 + 8,
        "unchanged undeletable tasks were reopened on every lap: {unchanged:?}"
    );

    let changed = 5;
    for path in paths.iter().step_by(37).take(changed) {
        rewrite_fixture(path, |metadata| metadata.command.push_str(" # edited"));
    }
    work_counts::reset();
    // Three passes from anywhere in the lap reach every task at least once.
    for _ in 0..3 {
        assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    }
    let after_change = work_counts::get();
    eprintln!("3 passes after {changed} rewrites: {after_change:?}");
    assert!(
        after_change.metadata_reads >= changed && after_change.metadata_reads <= 2 * changed,
        "expected only the {changed} rewritten tasks to be read again: {after_change:?}"
    );
    assert!(paths.iter().all(|path| path.json.exists()));
}

/// Running tasks whose recorded process is alive, and finished tasks that a
/// registry in this process still owns while it removes their scratch folder,
/// are kept on every lap. Later laps check that process or that ownership
/// instead of reopening and rereading each task, and judge a task again as
/// soon as the process exits or the ownership ends.
#[cfg(unix)]
#[test]
fn watchdog_cost_persisted_gc_skips_unchanged_running_and_scratch_owned_tasks() {
    const EACH: usize = 100;
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    // Spawned before the fixtures are written, so their start times are not
    // earlier than the process start (an older task start would read as a
    // recycled process id).
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("300")
        .spawn()
        .unwrap();
    let mut running = Vec::new();
    for _ in 0..EACH {
        let (_, paths) = fixture(storage.path(), "session-running", true, 0);
        rewrite_fixture(&paths, |metadata| {
            metadata.mark_running(child.id(), child.id() as i32);
            metadata.finished_at = None;
            metadata.duration_ms = None;
        });
        running.push(paths);
    }
    let mut owned = Vec::new();
    let mut owners = Vec::new();
    for index in 0..EACH {
        let (_, paths) = fixture(storage.path(), "session-owned", true, 2);
        rewrite_fixture(&paths, |metadata| {
            metadata.sandbox_temp_dir = Some(storage.path().join(format!("scratch-{index}")));
        });
        owners.push(DbWriteOrder::for_task("session-owned", &paths.task_id));
        owned.push(paths);
    }

    gc_until_lap(&registry, storage.path(), 1);
    work_counts::reset();
    for _ in 0..8 {
        assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    }
    let unchanged = work_counts::get();
    eprintln!(
        "8 passes over {EACH} running and {EACH} scratch-owned unchanged tasks: {unchanged:?}"
    );
    assert_eq!(
        unchanged.metadata_reads, 0,
        "unchanged running or scratch-owned tasks were reread on every lap: {unchanged:?}"
    );
    assert_eq!(gc_health(storage.path()).remembered_tasks, 2 * EACH);
    assert!(running.iter().chain(&owned).all(|path| path.json.exists()));

    // The ownership ends: the finished, delivered tasks are deleted on the
    // next lap.
    drop(owners);
    let laps = gc_health(storage.path()).laps_completed;
    gc_until_lap(&registry, storage.path(), laps + 1);
    assert!(
        owned.iter().all(|path| !path.dir.exists()),
        "a remembered task outlived the end of its scratch ownership"
    );

    // The process exits: the running tasks are read and judged again.
    child.kill().unwrap();
    child.wait().unwrap();
    work_counts::reset();
    let laps = gc_health(storage.path()).laps_completed;
    gc_until_lap(&registry, storage.path(), laps + 1);
    let after_exit = work_counts::get();
    eprintln!("one lap after the recorded process exited: {after_exit:?}");
    assert!(
        after_exit.metadata_reads >= EACH,
        "running tasks were not judged again after their process exited: {after_exit:?}"
    );
}

fn gc_health(storage: &Path) -> crate::bash_background::PersistedGcHealth {
    super::super::gc_memo::persisted_gc_health_for(&canonicalized_path(&storage.join("bash-tasks")))
        .expect("sweep health recorded")
}

/// Runs sweep passes until `laps` laps over the store have completed.
fn gc_until_lap(registry: &BgTaskRegistry, storage: &Path, laps: u64) {
    for _ in 0..64 {
        registry.maybe_gc_persisted(storage).unwrap();
        if gc_health(storage).laps_completed >= laps {
            return;
        }
    }
    panic!("the sweep never completed lap {laps}");
}

#[cfg(unix)]
fn measured_gc_lap(registry: &BgTaskRegistry, storage: &Path, label: &str) -> (usize, usize) {
    let next_lap = gc_health(storage).laps_completed + 1;
    let mut passes = Vec::new();
    for _ in 0..64 {
        work_counts::reset();
        registry.maybe_gc_persisted(storage).unwrap();
        let counts = work_counts::get();
        passes.push((
            counts.metadata_opens,
            counts.metadata_reads,
            counts.metadata_writes,
        ));
        if gc_health(storage).laps_completed >= next_lap {
            eprintln!("{label}: per-pass (metadata opens, reads, writes) = {passes:?}");
            return (
                passes.iter().map(|counts| counts.0).sum(),
                passes.iter().map(|counts| counts.2).sum(),
            );
        }
    }
    panic!("the measured sweep never completed lap {next_lap}");
}

#[cfg(unix)]
#[test]
#[ignore = "measurement; compare idle GC with actual bundle deletion"]
fn shell_cpu_persisted_gc_measurement() {
    for tasks in [16, 128, 512] {
        for delivered in [false, true] {
            let storage = tempfile::tempdir().unwrap();
            let registry = BgTaskRegistry::default();
            for _ in 0..tasks {
                fixture(storage.path(), "history", delivered, 2);
            }
            let pass = |label| {
                work_counts::reset();
                let wall = Instant::now();
                let cpu = cleanup_phase_timing::cleanup_cpu_ns();
                let removed = registry.maybe_gc_persisted(storage.path()).unwrap();
                let cpu = cleanup_phase_timing::cleanup_cpu_ns() - cpu;
                let work = work_counts::get();
                eprintln!("SHELL_CPU gc tasks={tasks} delivered={delivered} phase={label} removed={removed} cpu_us/pass={:.2} wall_us/pass={:.2} work={work:?}", cpu as f64 / 1e3, wall.elapsed().as_secs_f64() * 1e6);
                removed
            };
            let removed = pass("cold");
            assert_eq!(removed > 0, delivered);
            if !delivered {
                gc_until_lap(&registry, storage.path(), 1);
                assert_eq!(pass("confirm-images"), 0);
                gc_until_lap(&registry, storage.path(), 2);
                assert_eq!(pass("warm"), 0);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn watchdog_cost_persisted_gc_session_churn_does_not_reopen_terminal_history() {
    const SESSIONS: usize = 50;
    const FINISHED: usize = 2_000;
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut history = Vec::new();
    for index in 0..FINISHED {
        history.push(
            fixture(
                storage.path(),
                &format!("session-{}", index % SESSIONS),
                false,
                2,
            )
            .1,
        );
    }
    let mut running = Vec::new();
    for index in 0..4 {
        let (_, paths) = fixture(storage.path(), &format!("session-{index}"), false, 0);
        rewrite_fixture(&paths, |metadata| {
            metadata.mark_running(std::process::id(), std::process::id() as i32);
            metadata.finished_at = None;
            metadata.duration_ms = None;
        });
        running.push(paths);
    }
    // Initialize the completed-lap counter without visiting tasks, so the
    // measured cold lap includes every record's first metadata read.
    registry
        .gc_persisted_with_clock(storage.path(), SystemTime::now, false)
        .unwrap();
    measured_gc_lap(
        &registry,
        storage.path(),
        "2000 finished / 50 sessions + 4 running, cold",
    );
    assert_eq!(
        measured_gc_lap(&registry, storage.path(), "unchanged warm lap"),
        (0, 0),
    );

    // A new task changes the session directory's mtime, but none of its
    // siblings' metadata or task directories. Only the new records need opens.
    let mut new_tasks = Vec::new();
    for index in 0..SESSIONS {
        let session = format!("session-{index}");
        let (_, paths) = fixture(storage.path(), &session, false, 2);
        // Force a distinct session stamp even on coarse timestamp filesystems.
        filetime::set_file_mtime(
            &paths.session_dir,
            filetime::FileTime::from_unix_time(1_700_000_000 + index as i64, 0),
        )
        .unwrap();
        new_tasks.push(paths);
    }
    let churn = measured_gc_lap(&registry, storage.path(), "one new task per session");
    assert_eq!(churn.1, 0, "a keep-only sweep wrote task metadata");
    assert!(
        churn.0 <= 3 * SESSIONS,
        "session churn reopened terminal history: {churn:?}"
    );
    assert!(history.iter().all(|paths| paths.json.exists()));

    for paths in new_tasks {
        delete_task_bundle(&paths).unwrap();
    }
    assert_eq!(
        measured_gc_lap(&registry, storage.path(), "new sibling tasks removed"),
        (0, 0),
    );

    // A metadata change still invalidates a running task's verdict immediately,
    // even when its recorded process remains alive. Remove that process from
    // the terminal record so it is safe to collect the synthetic fixture.
    for paths in &running {
        rewrite_fixture(paths, |metadata| {
            metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
            metadata.child_pid = None;
            metadata.pgid = None;
            metadata.completion_delivered = true;
        });
    }
    assert_eq!(
        registry.maybe_gc_persisted(storage.path()).unwrap(),
        running.len()
    );
    assert!(running.iter().all(|paths| !paths.dir.exists()));
}

#[test]
fn watchdog_cost_terminal_persist_retry_does_not_rewrite_a_successful_retry() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (metadata, paths) = fixture(storage.path(), "session", false, 0);
    registry
        .insert_rehydrated_task(metadata, paths.clone(), false)
        .unwrap();
    let task = registry.task(&paths.task_id).unwrap();
    // A dirty flag alone no longer requires a replacement when the terminal
    // record already matches disk. Give the successful retry a real change.
    task.lock_state().unwrap().metadata.status_reason = Some("retry persisted this reason".into());
    task.terminal_persist_dirty.store(true, Ordering::SeqCst);
    let (checked_tx, checked_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel();
    let retry_registry = registry.clone();
    let retry_task = task.clone();
    let retry = std::thread::spawn(move || {
        TERMINAL_PERSIST_AFTER_DIRTY_CHECK.with(|slot| {
            slot.replace(Some(Box::new(move || {
                checked_tx.send(()).unwrap();
                resume_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            })));
        });
        work_counts::reset();
        retry_registry.retry_terminal_persist(&retry_task).unwrap();
        work_counts::get().metadata_writes
    });
    checked_rx.recv_timeout(Duration::from_secs(30)).unwrap();
    work_counts::reset();
    registry.retry_terminal_persist(&task).unwrap();
    let first = work_counts::get().metadata_writes;
    resume_tx.send(()).unwrap();
    let concurrent = retry.join().unwrap();
    work_counts::reset();
    for _ in 0..20 {
        registry.retry_terminal_persist(&task).unwrap();
    }
    let sequential = work_counts::get().metadata_writes;
    eprintln!("terminal persist writes: successful retry={first}, concurrent retry={concurrent}, 20 later retries={sequential}");
    assert_eq!(first, 1);
    assert_eq!(
        super::super::persistence::read_task(&paths.json)
            .unwrap()
            .status_reason
            .as_deref(),
        Some("retry persisted this reason")
    );
    assert!(!task.terminal_persist_dirty.load(Ordering::SeqCst));
    assert_eq!(sequential, 0);
    assert_eq!(
        concurrent, 0,
        "another caller already persisted this terminal state"
    );
}

#[test]
fn metadata_persistence_equal_terminal_retry_clears_dirty_without_replacement() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (metadata, paths) = fixture(storage.path(), "session", false, 0);
    registry
        .insert_rehydrated_task(metadata, paths.clone(), false)
        .unwrap();
    let task = registry.task(&paths.task_id).unwrap();
    task.terminal_persist_dirty.store(true, Ordering::SeqCst);
    work_counts::reset();
    registry.retry_terminal_persist(&task).unwrap();
    assert!(!task.terminal_persist_dirty.load(Ordering::SeqCst));
    assert_eq!(work_counts::get().metadata_writes, 0);
    assert_eq!(work_counts::get().renames, 0);
}

#[test]
fn watchdog_cost_persisted_gc_selects_newly_eligible_history() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut paths = Vec::new();
    for _ in 0..4_000 {
        paths.push(fixture(storage.path(), "session", false, 2).1);
    }
    work_counts::reset();
    let start = Instant::now();
    registry.maybe_gc_persisted(storage.path()).unwrap();
    eprintln!(
        "4000-task cold invocation: {:?}, {:?}",
        start.elapsed(),
        work_counts::get()
    );
    gc_until_lap(&registry, storage.path(), 2);
    work_counts::reset();
    let start = Instant::now();
    registry.maybe_gc_persisted(storage.path()).unwrap();
    eprintln!(
        "4000-task warm invocation: {:?}, {:?}",
        start.elapsed(),
        work_counts::get()
    );
    for path in paths.iter().step_by(397).take(10) {
        rewrite_fixture(path, |metadata| metadata.completion_delivered = true);
    }
    work_counts::reset();
    let deleted = registry.maybe_gc_persisted(storage.path()).unwrap();
    let counts = work_counts::get();
    eprintln!("4000 tasks / 10 newly eligible: deleted={deleted}, {counts:?}");
    assert_eq!(
        deleted, 10,
        "newly eligible tasks waited behind unrelated history"
    );
    assert!(
        counts.metadata_reads <= 40,
        "unrelated metadata was reread: {counts:?}"
    );
    assert!(
        counts.gc_entries <= 128,
        "discovery exceeded its iterator budget: {counts:?}"
    );
}

fn persisted_gc_expiration_work(task_count: usize) -> work_counts::Counts {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let wall = SystemTime::now();
    let tick = Instant::now();
    let mut paths = Vec::new();
    for index in 0..task_count {
        let (_, path) = fixture(storage.path(), "session", true, 2);
        let modified = if index < 10 {
            wall - Duration::from_secs(23 * 60 * 60)
        } else {
            wall
        };
        filetime::set_file_mtime(&path.json, filetime::FileTime::from_system_time(modified))
            .unwrap();
        paths.push(path);
    }
    gc_until_lap(&registry, storage.path(), 1);
    registry
        .scheduled_gc_persisted(storage.path(), tick, || wall)
        .unwrap();
    work_counts::reset();
    let start = Instant::now();
    let sqlite_opens = crate::db::lifecycle::thread_counts::total_opens_on_this_thread(
        crate::db::lifecycle::SqliteStore::AftDb,
    );
    assert_eq!(
        registry
            .scheduled_gc_persisted(storage.path(), tick + Duration::from_secs(1), || wall
                + Duration::from_secs(2 * 60 * 60))
            .unwrap(),
        10
    );
    let counts = work_counts::get();
    assert_eq!(
        crate::db::lifecycle::thread_counts::total_opens_on_this_thread(
            crate::db::lifecycle::SqliteStore::AftDb
        ),
        sqlite_opens,
        "retention work opened an independent SQLite connection"
    );
    eprintln!(
        "{task_count} deadlines / 10 expired, validation paced: {:?}, {counts:?}",
        start.elapsed()
    );
    assert!(
        counts.gc_deadlines <= 11,
        "scanned future deadlines: {counts:?}"
    );
    assert_eq!(
        counts.gc_entries, 0,
        "validation ran before its next minute: {counts:?}"
    );
    assert!(
        counts.metadata_reads <= 40,
        "only ten due tasks may be opened: {counts:?}"
    );
    assert!(paths[..10].iter().all(|path| !path.dir.exists()));
    assert!(paths[10..].iter().all(|path| path.json.exists()));
    // The control only calibrates expiration work. Its complete small-store
    // lap is paced differently; exercise minute-slice resumption with history.
    if task_count == 10 {
        return counts;
    }
    work_counts::reset();
    registry
        .scheduled_gc_persisted(storage.path(), tick + Duration::from_secs(59), || wall)
        .unwrap();
    assert_eq!(work_counts::get().gc_entries, 0);
    work_counts::reset();
    registry
        .scheduled_gc_persisted(storage.path(), tick + Duration::from_secs(60), || wall)
        .unwrap();
    let entries = work_counts::get().gc_entries;
    assert!(
        entries > 0 && entries <= 128,
        "validation did not resume at its bounded minute rate: {entries}"
    );
    counts
}

#[test]
fn watchdog_cost_persisted_gc_deadlines_bypass_paced_validation() {
    let control = persisted_gc_expiration_work(10);
    let history = persisted_gc_expiration_work(4_000);
    // Windows bundle removal performs more identity checks than Unix. Measure
    // the deadline gate separately, then compare the same ten expirations with
    // and without retained history instead of assuming a platform's stat cost.
    let gate_work = |counts: work_counts::Counts| {
        (
            counts.opens - counts.gc_teardown_opens,
            counts.metadata_reads - counts.gc_teardown_metadata_reads,
            counts.stats - counts.gc_teardown_stats,
        )
    };
    let control_gate = gate_work(control);
    let history_gate = gate_work(history);
    eprintln!("deadline gate (opens, metadata reads, stats): control={control_gate:?}, history={history_gate:?}; total and teardown work: control={control:?}, history={history:?}");
    assert!(
        history_gate.0 <= control_gate.0 + 2,
        "deadline gate opens grew with retained history: {control_gate:?} -> {history_gate:?}"
    );
    assert!(history_gate.1 <= control_gate.1 + 2, "deadline gate metadata reads grew with retained history: {control_gate:?} -> {history_gate:?}");
    assert!(
        history_gate.2 <= control_gate.2 + 2,
        "deadline gate stats grew with retained history: {control_gate:?} -> {history_gate:?}"
    );
}

#[cfg(unix)]
#[test]
fn scheduled_gc_skips_quiet_listings_but_revisits_due_and_unconfirmed_tasks() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut history = Vec::new();
    for _ in 0..140 {
        history.push(fixture(storage.path(), "quiet", false, 2));
    }
    let (_, local) = fixture(storage.path(), "local writer", false, 2);
    let (_, unconfirmed) = fixture(storage.path(), "unconfirmed", false, 2);
    rewrite_fixture(&unconfirmed, |task| {
        task.status = BgTaskStatus::Running;
        task.finished_at = None;
    });
    let tick = Instant::now();
    let wall = SystemTime::now();
    let run = |minute: u64| {
        registry
            .scheduled_gc_persisted(
                storage.path(),
                tick + Duration::from_secs(minute * 60),
                || wall,
            )
            .unwrap()
    };
    assert_eq!(run(0), 0);
    assert_eq!(run(1), 0);
    assert_eq!(gc_health(storage.path()).laps_completed, 1);

    // Neither change updates a session listing. The observed marker belongs
    // to an unconfirmed task; unlike the time-based history it must be read
    // on the next ordinary validation slice, not at the next deep audit.
    fs::write(&unconfirmed.exit, b"0\n").unwrap();
    let (metadata, foreign) = &mut history[139];
    metadata.completion_delivered = true;
    let mut replacement = serde_json::to_vec(metadata).unwrap();
    let original_len = fs::metadata(&foreign.json).unwrap().len() as usize;
    assert!(replacement.len() <= original_len);
    replacement.resize(original_len, b' ');
    crate::file_identity::replace_keeping_times(&foreign.json, &replacement);
    let foreign = foreign.clone();
    work_counts::reset();
    assert_eq!(run(10), 0);
    let counts = work_counts::get();
    assert!(
        counts.gc_entries < 10,
        "quiet task entries were read: {counts:?}"
    );
    assert!(
        counts.stats < 40,
        "quiet tasks were individually checked: {counts:?}"
    );
    assert_eq!(gc_health(storage.path()).remembered_tasks, 141);
    assert!(
        foreign.json.exists(),
        "foreign change was validated during a shallow lap"
    );
    assert!(read_task_at(
        &resolve_task_layout(&unconfirmed.session_dir, &unconfirmed.task_id).unwrap()
    )
    .unwrap()
    .is_terminal());

    // Local writes to an indexed task don't need a new validation slice.
    rewrite_fixture(&local, |task| task.completion_delivered = true);
    work_counts::reset();
    assert_eq!(
        run(11),
        1,
        "small-store validation is paced but writer deadlines are not"
    );
    assert!(!local.json.exists());
    assert_eq!(work_counts::get().gc_entries, 0);

    // A deep audit must detect nested foreign changes even when neither the
    // session folder nor the replacement file's timestamps reveal them.
    assert_eq!(run(61) + run(62), 1);
    assert!(!foreign.json.exists());
}

#[test]
fn watchdog_cost_persisted_gc_restarts_unfinished_shallow_lap_when_deep_audit_is_due() {
    use super::super::gc_cursor::GC_ENTRY_BUDGET;

    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let history: Vec<_> = (0..=GC_ENTRY_BUDGET)
        .map(|index| fixture(storage.path(), &format!("quiet-{index}"), false, 2))
        .collect();
    let tick = Instant::now();
    let wall = SystemTime::now();
    let run = |minute: u64| {
        work_counts::reset();
        let deleted = registry
            .scheduled_gc_persisted(
                storage.path(),
                tick + Duration::from_secs(minute * 60),
                || wall,
            )
            .unwrap();
        assert!(work_counts::get().gc_entries <= GC_ENTRY_BUDGET);
        deleted
    };
    let cold_finish = (0..10)
        .find(|&minute| {
            assert_eq!(run(minute), 0);
            gc_health(storage.path()).laps_completed == 1
        })
        .expect("initial deep audit did not finish");

    let deep_due = cold_finish + 60;
    assert_eq!(run(deep_due - 1), 0);
    assert_eq!(work_counts::get().gc_entries, GC_ENTRY_BUDGET);
    let shallow = gc_health(storage.path());
    assert_eq!(
        shallow.last_pass_tasks, 0,
        "quiet listings were not skipped"
    );
    assert_eq!(shallow.laps_completed, 1, "shallow lap already finished");

    // The shallow slice skipped the first budget of session listings. Change
    // every session so the test doesn't depend on directory iteration order.
    for (mut metadata, paths) in history.iter().cloned() {
        metadata.completion_delivered = true;
        let mut replacement = serde_json::to_vec(&metadata).unwrap();
        replacement.resize(fs::metadata(&paths.json).unwrap().len() as usize, b' ');
        crate::file_identity::replace_keeping_times(&paths.json, &replacement);
    }

    (deep_due..deep_due + 10)
        .find(|&minute| {
            run(minute);
            gc_health(storage.path()).laps_completed == 2
        })
        .expect("deep audit did not finish after interrupting the shallow lap");
    assert!(
        history.iter().all(|(_, paths)| !paths.json.exists()),
        "the first lap to finish after the deadline missed quiet sessions"
    );
}

#[test]
fn persisted_gc_retires_stale_delivered_pipe_launches_but_not_ambiguous_starts() {
    for (name, delivered, retain_owner) in [
        ("aborted", true, false),
        ("owned", true, true),
        ("undelivered", false, false),
    ] {
        let storage = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let (_, paths) = fixture(storage.path(), name, delivered, 2);
        rewrite_fixture(&paths, |task| {
            task.status = BgTaskStatus::Starting;
            task.finished_at = None;
        });
        let _owner = retain_owner.then(|| DbWriteOrder::for_task(name, &paths.task_id));
        assert_eq!(
            registry.maybe_gc_persisted(storage.path()),
            Ok(usize::from(name == "aborted")),
            "{name} launch"
        );
        assert_eq!(paths.json.exists(), name != "aborted");
    }
}

#[test]
fn watchdog_cost_persisted_gc_many_roots_share_one_store_sweep() {
    let storage = tempfile::tempdir().unwrap();
    for _ in 0..4_000 {
        fixture(storage.path(), "session", false, 2);
    }
    let registries: Vec<_> = (0..170).map(|_| BgTaskRegistry::default()).collect();
    let start = Instant::now();
    for registry in &registries {
        registry.request_persisted_gc(storage.path());
    }
    let deadline = Instant::now() + Duration::from_secs(30);
    while registries
        .iter()
        .any(|registry| registry.persisted_gc_thread().is_none())
    {
        assert!(Instant::now() < deadline, "shared sweep did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    let runs: u64 = registries
        .iter()
        .map(|registry| registry.inner.persisted_gc_runs.load(Ordering::SeqCst))
        .sum();
    eprintln!(
        "170 roots / one 4000-task store: {runs} sweeps in {:?}",
        start.elapsed()
    );
    assert_eq!(runs, 1, "project roots multiplied shared-store work");
}

#[test]
fn gc_grace_rechecks_clock_after_mid_pass_ack() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (mut metadata, paths) = fixture(storage.path(), "session", false, 2);
    fs::write(&paths.stdout, b"saved output\n").unwrap();
    let pass_started = SystemTime::now();
    let rewritten_at = pass_started + Duration::from_secs(1);
    let examined_at = pass_started + Duration::from_secs(2);
    let write_paths = paths.clone();
    let mut clock_samples = Vec::new();
    let deleted = with_gc_after_start_for_test(
        move || {
            metadata.completion_delivered = true;
            let task = resolve_task_layout(&write_paths.session_dir, &write_paths.task_id).unwrap();
            write_task_at(&task, &metadata).unwrap();
            filetime::set_file_mtime(
                &write_paths.json,
                filetime::FileTime::from_system_time(rewritten_at),
            )
            .unwrap();
        },
        || {
            registry
                .gc_persisted_with_clock(
                    storage.path(),
                    || {
                        let now = if clock_samples.is_empty() {
                            pass_started
                        } else {
                            examined_at
                        };
                        clock_samples.push(now);
                        now
                    },
                    true,
                )
                .unwrap()
        },
    );
    assert_eq!(
        deleted, 0,
        "acknowledged output lost its modification grace"
    );
    assert!(paths.json.exists(), "the rewritten task bundle was deleted");
    assert_eq!(fs::read(&paths.stdout).unwrap(), b"saved output\n");
    // Keeping future timestamps alone would mask reuse of the pass-start
    // clock. Require a fresh sample after the acknowledgement as well.
    assert_eq!(clock_samples, [pass_started, examined_at]);
}

#[test]
fn gc_stamp_cache_revalidates_same_time_metadata_replacement() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (_, paths) = fixture(storage.path(), "session", false, 2);
    gc_until_lap(&registry, storage.path(), 1);
    let stamp = super::super::gc_memo::Stamp::of(&paths.json).unwrap();
    work_counts::reset();
    assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    let unchanged = work_counts::get();
    assert_eq!(
        unchanged.metadata_reads, 0,
        "an unchanged task lost its cached verdict: {unchanged:?}"
    );
    assert_eq!(
        super::super::gc_memo::Stamp::of(&paths.json).unwrap(),
        stamp
    );

    // Keep size, modification time and Windows creation time identical, and
    // bypass writer notifications so only the replacement's identity can make
    // the cached verdict demand validation.
    let original = fs::read_to_string(&paths.json).unwrap();
    let rewritten = original.replacen("watchdog-fixture", "Watchdog-fixture", 1);
    assert_ne!(original, rewritten);
    assert_eq!(original.len(), rewritten.len());
    crate::file_identity::replace_keeping_times(&paths.json, rewritten.as_bytes());
    work_counts::reset();
    assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    let changed = work_counts::get();
    eprintln!("cached metadata: unchanged={unchanged:?}; same-size/time replacement={changed:?}");
    assert!(
        changed.metadata_reads > 0,
        "a real metadata replacement bypassed validation: {changed:?}"
    );
    assert!(paths.json.exists());
    let task = resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap();
    assert_eq!(read_task_at(&task).unwrap().command, "Watchdog-fixture");
}

/// Remembering undeletable tasks must not delay or prevent deletion: a pass
/// that runs out of budget says so and the next resumes where it stopped,
/// deletable tasks are all removed within one lap, and a remembered task that
/// becomes deletable (its result is delivered) is removed on the next lap.
#[test]
fn watchdog_cost_persisted_gc_resumes_partial_pass_and_still_deletes() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut due = Vec::new();
    let mut kept = Vec::new();
    for index in 0..400 {
        if index % 2 == 0 {
            due.push(fixture(storage.path(), "session", true, 2).1);
        } else {
            kept.push(fixture(storage.path(), "session", false, 2).1);
        }
    }

    let first = registry.maybe_gc_persisted(storage.path()).unwrap();
    let health = gc_health(storage.path());
    assert!(
        health.last_pass_out_of_budget,
        "a pass that stopped at its budget did not say so: {health:?}"
    );
    assert!(health.last_pass_tasks < 128, "{health:?}");
    assert_eq!(health.last_pass_evaluated, health.last_pass_tasks);
    assert!(first > 0 && first < due.len(), "first pass deleted {first}");

    let second = registry.maybe_gc_persisted(storage.path()).unwrap();
    let health = gc_health(storage.path());
    assert!(second > 0, "the second pass made no progress");
    // The second pass resumed where the first stopped: it reached no task the
    // first pass had already judged and remembered.
    assert_eq!(health.last_pass_unchanged, 0, "{health:?}");
    assert_eq!(health.last_pass_evaluated, health.last_pass_tasks);

    gc_until_lap(&registry, storage.path(), 1);
    let health = gc_health(storage.path());
    assert!(!health.last_pass_out_of_budget, "{health:?}");
    assert!(health.last_error.is_none(), "{health:?}");
    assert_eq!(health.remembered_tasks, kept.len(), "{health:?}");
    assert!(
        due.iter().all(|path| !path.dir.exists()),
        "a delivered task survived a whole lap"
    );
    assert!(kept.iter().all(|path| path.json.exists()));

    // Deleting the delivered tasks changed their session folder, which is
    // part of every remembered verdict there, so the next lap judges the kept
    // tasks once more. The lap after that judges nothing.
    gc_until_lap(&registry, storage.path(), 2);
    for _ in 0..8 {
        registry.maybe_gc_persisted(storage.path()).unwrap();
        let health = gc_health(storage.path());
        assert_eq!(health.last_pass_evaluated, 0, "{health:?}");
        if health.laps_completed >= 3 {
            break;
        }
    }

    rewrite_fixture(&kept[0], |metadata| metadata.completion_delivered = true);
    let laps = gc_health(storage.path()).laps_completed;
    gc_until_lap(&registry, storage.path(), laps + 1);
    assert!(
        !kept[0].dir.exists(),
        "a remembered task stayed after its result was delivered"
    );
    assert!(kept[1..].iter().all(|path| path.json.exists()));
    assert_eq!(
        gc_health(storage.path()).remembered_tasks,
        kept.len() - 1,
        "the deleted task's verdict outlived it"
    );
}

/// A task store that exists but cannot be walked is reported on the health
/// surface; the pass must not look like a sweep that found nothing to do.
#[test]
fn watchdog_cost_unreadable_task_store_is_reported_not_treated_as_empty() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    fs::write(storage.path().join("bash-tasks"), b"not a folder").unwrap();
    assert_eq!(registry.maybe_gc_persisted(storage.path()).unwrap(), 0);
    let health = gc_health(storage.path());
    assert!(health.last_error.is_some(), "{health:?}");
    assert_eq!(health.laps_completed, 0, "{health:?}");
    assert!(crate::bash_background::persisted_gc_health().roots_failing >= 1);
}

/// A session that cannot be opened must not keep readable sessions from being swept.
#[cfg(unix)]
#[test]
fn watchdog_cost_unreadable_session_does_not_hide_remaining_tasks() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    struct RestorePermissions(PathBuf);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ =
                fs::set_permissions(&self.0, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        }
    }

    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (_, readable) = fixture(storage.path(), "readable-session", true, 2);
    let (_, unreadable) = fixture(storage.path(), "unreadable-session", true, 2);
    let restore = RestorePermissions(unreadable.session_dir.clone());
    fs::set_permissions(
        &unreadable.session_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0),
    )
    .unwrap();

    registry.maybe_gc_persisted(storage.path()).unwrap();

    drop(restore);
    assert!(
        !readable.dir.exists(),
        "a due task in a readable session was not deleted"
    );
    assert!(
        unreadable.dir.exists(),
        "a task in the unreadable session should not have been visited"
    );
    let health = gc_health(storage.path());
    assert_eq!(health.last_pass_unreadable_sessions, 1, "{health:?}");
    assert_eq!(health.last_pass_directory_read_errors, 0, "{health:?}");
    assert!(
        health
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(&unreadable.session_dir.display().to_string())),
        "the skipped session was not named in health: {health:?}"
    );
    assert_eq!(
        health.laps_completed, 0,
        "an incomplete scan looked clean: {health:?}"
    );
    assert!(
        !health.last_pass_out_of_budget,
        "the scan error is not a budget overrun: {health:?}"
    );
    assert!(crate::bash_background::persisted_gc_health().roots_failing >= 1);
}

/// A failed session read must not prevent stale verdicts in readable sessions
/// from being pruned at the end of the store walk.
#[cfg(unix)]
#[test]
fn watchdog_cost_unreadable_session_prunes_stale_readable_memo() {
    if unsafe { libc::geteuid() } == 0 {
        return;
    }

    struct RestorePermissions(PathBuf);
    impl Drop for RestorePermissions {
        fn drop(&mut self) {
            let _ =
                fs::set_permissions(&self.0, std::os::unix::fs::PermissionsExt::from_mode(0o700));
        }
    }

    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (_, readable) = fixture(storage.path(), "readable-session", false, 2);
    let (_, unreadable) = fixture(storage.path(), "unreadable-session", false, 2);
    gc_until_lap(&registry, storage.path(), 1);
    assert_eq!(gc_health(storage.path()).remembered_tasks, 2);

    fs::remove_dir_all(&readable.dir).unwrap();
    let restore = RestorePermissions(unreadable.session_dir.clone());
    fs::set_permissions(
        &unreadable.session_dir,
        std::os::unix::fs::PermissionsExt::from_mode(0),
    )
    .unwrap();

    registry.maybe_gc_persisted(storage.path()).unwrap();

    drop(restore);
    let health = gc_health(storage.path());
    assert_eq!(
        health.remembered_tasks, 1,
        "the deleted readable task's verdict survived the failed lap: {health:?}"
    );
    assert_eq!(health.last_pass_unreadable_sessions, 1, "{health:?}");
    assert!(
        health
            .last_error
            .as_deref()
            .is_some_and(|error| error.contains(&unreadable.session_dir.display().to_string())),
        "the unreadable session was not named in health: {health:?}"
    );
    assert_eq!(health.laps_completed, 1, "an incomplete scan looked clean");
    assert!(crate::bash_background::persisted_gc_health().roots_failing >= 1);
}

#[test]
fn watchdog_cost_undelivered_retention_retires_remembered_task_in_live_worktree() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let worktree = storage.path().join("worktree");
    fs::create_dir_all(&worktree).unwrap();
    let (_, paths) = fixture(storage.path(), "session", false, 6);
    rewrite_fixture(&paths, |metadata| {
        metadata.project_root = Some(worktree.clone());
        metadata.workdir = worktree.clone();
    });
    gc_until_lap(&registry, storage.path(), 1);
    assert!(
        paths.json.exists(),
        "an undelivered result was retired before seven days"
    );
    assert_eq!(gc_health(storage.path()).remembered_tasks, 1);

    let after_retention = SystemTime::now() + Duration::from_secs(2 * 24 * 3600);
    registry
        .gc_persisted_with_clock(storage.path(), || after_retention, false)
        .unwrap();
    assert!(
        worktree.is_dir() && !paths.dir.exists(),
        "the deadline did not collect a remembered result in an existing worktree"
    );
    assert_eq!(
        registry
            .try_health_counts()
            .unwrap()
            .retired_undelivered_completions,
        1
    );
}

#[test]
fn watchdog_cost_undelivered_retention_collects_old_results_regardless_of_paths() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (_, abandoned) = fixture(storage.path(), "session", false, 8);
    let (_, recent) = fixture(storage.path(), "session", false, 6);
    let (_, workdir_live) = fixture(storage.path(), "session", false, 8);
    rewrite_fixture(&workdir_live, |metadata| {
        metadata.workdir = storage.path().to_path_buf();
        metadata.project_root = None;
    });
    let (_, root_live) = fixture(storage.path(), "session", false, 8);
    rewrite_fixture(&root_live, |metadata| {
        metadata.project_root = Some(storage.path().to_path_buf());
    });
    registry.maybe_gc_persisted(storage.path()).unwrap();
    assert!(
        !abandoned.json.exists(),
        "deleted-worktree completion retained forever"
    );
    assert!(recent.json.exists());
    assert!(!workdir_live.json.exists() && !root_live.json.exists());
    assert_eq!(
        registry
            .try_health_counts()
            .unwrap()
            .retired_undelivered_completions,
        3
    );
}

/// The collector runs every few seconds, so a pass that retires nothing must
/// stay out of the log; a pass that retires something still reports it.
#[test]
fn watchdog_cost_undelivered_retention_is_logged_only_when_nonzero() {
    const LINE: &str = "expired undelivered completions";
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (_, idle_lines) = crate::logging::capture_log_lines(|| {
        registry.maybe_gc_persisted(storage.path()).unwrap();
    });
    assert!(
        !idle_lines.iter().any(|line| line.contains(LINE)),
        "a pass that retired nothing was logged: {idle_lines:?}"
    );

    let (_, abandoned) = fixture(storage.path(), "session", false, 8);
    let (_, lines) = crate::logging::capture_log_lines(|| {
        registry.maybe_gc_persisted(storage.path()).unwrap();
    });
    assert!(!abandoned.json.exists());
    assert!(
        lines
            .iter()
            .any(|line| line.contains(&format!("retired 1 {LINE}"))),
        "a pass that retired a completion was not logged: {lines:?}"
    );
}

#[test]
fn watchdog_cost_scheduler_does_not_own_idle_registries() {
    let registry = BgTaskRegistry::default();
    let weak = Arc::downgrade(&registry.inner);
    registry.start_watchdog();
    drop(registry);
    let deadline = Instant::now() + Duration::from_secs(15);
    while weak.strong_count() > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        weak.strong_count(),
        0,
        "watchdog keeps an idle project registry alive forever"
    );
}

#[cfg(unix)]
#[test]
fn watchdog_cost_adopted_live_pid_uses_kernel_exit_and_delivers_once() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let (mut metadata, paths) = fixture(storage.path(), "session", false, 0);
    metadata.mark_running(child.id(), child.id() as i32);
    metadata.finished_at = None;
    metadata.duration_ms = None;
    write_task_at(
        &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
        &metadata,
    )
    .unwrap();
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    let task = registry.task(&paths.task_id).unwrap();
    work_counts::reset();
    for _ in 0..120 {
        registry.poll_task(&task).unwrap();
        registry.reap_child(&task);
    }
    let counts = work_counts::get();
    fs::write(&paths.exit, b"0").unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    registry.poll_task(&task).unwrap();
    registry.poll_task(&task).unwrap();
    assert_eq!(counts.opens, 0, "adopted live PID polled its marker");
    assert_eq!(
        registry
            .observed_status(&paths.task_id, "session", 0)
            .unwrap()
            .info
            .status,
        BgTaskStatus::Completed
    );
    assert_eq!(
        registry.drain_completions().len(),
        1,
        "exit was delivered more than once"
    );
}

#[test]
fn watchdog_cost_failed_cleanup_deletion_is_retried() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (metadata, paths) = fixture(storage.path(), "session", true, 2);
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    let hidden = paths.control_dir.join("hidden-metadata.json");
    fs::rename(&paths.json, &hidden).unwrap();
    registry.cleanup_finished(Duration::ZERO);
    assert!(
        registry.task(&paths.task_id).is_some(),
        "failed deletion discarded the only retry candidate"
    );
    fs::rename(hidden, &paths.json).unwrap();
    registry.cleanup_finished(Duration::ZERO);
    assert!(registry.task(&paths.task_id).is_none());
    assert!(!paths.dir.exists());
}

#[cfg(unix)]
#[test]
fn watchdog_cost_terminal_scratch_retry_does_not_reread_exit_marker() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (mut metadata, paths) = fixture(storage.path(), "session", false, 0);
    let scratch = storage.path().join("scratch");
    fs::create_dir(&scratch).unwrap();
    metadata.mode = BgMode::Pty;
    // Model a leader that exits while its process group still has descendants.
    // The test's own group stays alive until cleanup is explicitly unblocked.
    metadata.mark_running(std::process::id(), unsafe { libc::getpgrp() });
    metadata.finished_at = None;
    metadata.duration_ms = None;
    metadata.sandbox_temp_dir = Some(scratch.clone());
    write_task_at(
        &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
        &metadata,
    )
    .unwrap();
    fs::write(&paths.exit, b"0\n").unwrap();
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    let task = registry.task(&paths.task_id).unwrap();
    let mut awaiting_reader = HashMap::new();
    let mut pass = || {
        super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut awaiting_reader);
    };
    pass();
    assert!(
        !task.is_running(),
        "the written marker must settle the leader"
    );
    assert_eq!(
        registry.running_tasks().len(),
        1,
        "scratch still needs cleanup"
    );

    work_counts::reset();
    for _ in 0..20 {
        pass();
    }
    let counts = work_counts::get();
    assert_eq!(
        counts.marker_reads, 0,
        "a terminal cleanup retry re-read the marker"
    );
    assert_eq!(
        counts.metadata_reads, 0,
        "a terminal cleanup retry resolved the layout"
    );
    assert_eq!(counts.opens, 0);
    assert!(scratch.exists());
    assert_eq!(registry.drain_completions().len(), 1);

    // Once the process group is gone, the same watchdog candidate must still
    // settle scratch retention and retire, without observing the exit again.
    {
        let mut state = task.lock_state().unwrap();
        state.metadata.child_pid = None;
        state.metadata.pgid = None;
    }
    pass();
    assert!(registry.running_tasks().is_empty());
    assert!(
        scratch.exists(),
        "scratch must remain readable during retention"
    );
}

/// Opt-in plain-read census of the live task store; no DB or GC is involved.
#[cfg(unix)]
#[test]
#[ignore = "requires an explicitly supplied live task storage root"]
fn watchdog_cost_live_storage_marker_census() {
    let root = std::env::var_os("AFT_WATCHDOG_CENSUS_ROOT")
        .expect("supply the task store root explicitly");
    let mut running = Vec::new();
    for namespace in fs::read_dir(root).unwrap().flatten() {
        let Ok(sessions) = fs::read_dir(namespace.path().join("bash-tasks")) else {
            continue;
        };
        for session in sessions.flatten() {
            let Ok(folders) = fs::read_dir(session.path()) else {
                continue;
            };
            for folder in folders.flatten() {
                let path = folder.path().join("control/metadata.json");
                let Ok(metadata) = super::super::persistence::read_task(&path) else {
                    continue;
                };
                if metadata.status == BgTaskStatus::Running
                    && metadata
                        .child_pid
                        .is_some_and(|pid| is_recorded_process_alive(pid, metadata.started_at))
                {
                    if let Ok(resolved) = resolve_task_layout(&session.path(), &metadata.task_id) {
                        running.push((metadata.project_root, resolved.paths));
                    }
                }
            }
        }
    }
    let mut per_root = BTreeMap::new();
    work_counts::reset();
    for (root, paths) in &running {
        let _ = read_exit_marker(paths);
        *per_root.entry(root.clone()).or_insert(0usize) += 1;
    }
    let counts = work_counts::get();
    eprintln!("LIVE marker path: {} recorded-live tasks, {} roots, {counts:?}; per-root task counts {:?}; per-minute opens={} reads={} stats={}", running.len(), per_root.len(), per_root.values().collect::<Vec<_>>(), counts.opens*120, (counts.metadata_reads+counts.marker_reads)*120, counts.stats*120);
    assert!(!running.is_empty());
}

#[test]
fn watchdog_cost_persisted_gc_recurs_without_a_new_replay() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    registry.request_persisted_gc(storage.path());
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let done = persisted_gc_slots()
            .lock()
            .unwrap()
            .get(&canonicalized_path(storage.path()))
            .is_some_and(|slot| !slot.running);
        if done {
            break;
        }
        assert!(Instant::now() < deadline, "initial GC did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
    let (_, paths) = fixture(storage.path(), "later-session", true, 2);
    persisted_gc_slots()
        .lock()
        .unwrap()
        .get_mut(&canonicalized_path(storage.path()))
        .unwrap()
        .last_finished = Some((
        Instant::now() - Duration::from_secs(61),
        "aft-bash-task-gc".into(),
    ));
    BgTaskRegistry::request_recurring_persisted_gc(std::slice::from_ref(&registry));
    while paths.json.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !paths.json.exists(),
        "once-at-replay GC left later delivered bundles forever"
    );
}

#[test]
fn watchdog_cost_gc_recovers_unobserved_exit_in_an_unloaded_worktree() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (mut metadata, paths) = fixture(storage.path(), "session", false, 8);
    metadata.mark_running(999_999_999, 999_999_999);
    metadata.started_at = unix_millis() - 9 * 24 * 3600 * 1000;
    metadata.finished_at = None;
    write_task_at(
        &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
        &metadata,
    )
    .unwrap();
    fs::write(&paths.exit, b"0").unwrap();
    let old = filetime::FileTime::from_unix_time((unix_millis() / 1000) as i64 - 8 * 24 * 3600, 0);
    filetime::set_file_mtime(&paths.exit, old).unwrap();
    filetime::set_file_mtime(&paths.json, old).unwrap();
    registry.maybe_gc_persisted(storage.path()).unwrap();
    assert!(
        !paths.json.exists(),
        "a dead task with an exit marker stayed running forever"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn watchdog_cost_gc_recovers_markerless_tasks_only_after_grace() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (_, old) = fixture(storage.path(), "session", false, 2);
    let (_, recent) = fixture(storage.path(), "session", false, 2);
    for (paths, status) in [
        (&old, BgTaskStatus::Running),
        (&recent, BgTaskStatus::Killing),
    ] {
        rewrite_fixture(paths, |metadata| {
            metadata.mark_running(999_999_999, 999_999_999);
            metadata.status = status;
            metadata.exit_code = None;
            metadata.finished_at = None;
        });
    }
    fs::remove_file(&old.exit).unwrap();
    filetime::set_file_mtime(&recent.json, filetime::FileTime::now()).unwrap();

    registry.maybe_gc_persisted(storage.path()).unwrap();
    let read = |paths: &TaskPaths| super::super::persistence::read_task(&paths.json).unwrap();
    assert_eq!(read(&recent).status, BgTaskStatus::Killing);
    let recovered = read(&old);
    assert_eq!(recovered.status, BgTaskStatus::FateUnknown);
    assert_eq!(recovered.exit_code, None);
    assert!(recovered.finished_at.is_some());
    assert!(!recovered.completion_delivered);

    let after_grace = SystemTime::now() + Duration::from_secs(25 * 3600);
    registry
        .gc_persisted_with_clock(storage.path(), || after_grace, false)
        .unwrap();
    assert_eq!(read(&recent).status, BgTaskStatus::FateUnknown);
}

#[test]
fn watchdog_cost_inactive_harness_store_is_swept_without_binding_its_worktree() {
    let storage = tempfile::tempdir().unwrap();
    let runner = storage.path().join("runner");
    let opencode = storage.path().join("opencode");
    fs::create_dir_all(&runner).unwrap();
    let (_, paths) = fixture(&opencode, "old-session", true, 2);
    let output = opencode
        .join("tool-results")
        .join("old-session")
        .join("1-1-1.txt");
    fs::create_dir_all(output.parent().unwrap()).unwrap();
    fs::write(&output, "expired sibling output").unwrap();
    filetime::set_file_mtime(&output, filetime::FileTime::from_unix_time(0, 0)).unwrap();
    let registry = BgTaskRegistry::default();
    registry.request_persisted_gc(&runner);
    let work = super::super::watchdog::run_cleanup([registry.clone()]);
    assert_eq!(work.gc_requests, 2, "{work:?}");
    assert_eq!(work.tool_output_walks, 2, "{work:?}");
    assert!(
        !output.exists(),
        "inactive harness tool results were skipped"
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    while paths.json.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !paths.json.exists(),
        "inactive harness needed a deleted worktree to bind again before it could reap history"
    );
}

fn shared_tool_output_store(registry_count: usize) -> (tempfile::TempDir, Vec<BgTaskRegistry>) {
    let base = tempfile::tempdir().unwrap();
    let store = base.path().join("runner");
    for index in 0..217 {
        let session = store
            .join("tool-results")
            .join(format!("session-{}", index % 163));
        fs::create_dir_all(&session).unwrap();
        fs::write(session.join(format!("1-1-{index}.txt")), "retained output").unwrap();
    }
    let registries = (0..registry_count)
        .map(|_| {
            let registry = BgTaskRegistry::default();
            registry
                .inner
                .persisted_gc_storage
                .lock()
                .unwrap()
                .insert(store.clone());
            registry
        })
        .collect();
    (base, registries)
}

fn wait_for_shared_store_gc(store: &Path) {
    let key = canonicalized_path(store);
    let deadline = Instant::now() + Duration::from_secs(30);
    while persisted_gc_slots()
        .lock()
        .unwrap()
        .get(&key)
        .is_some_and(|slot| slot.running)
    {
        assert!(Instant::now() < deadline, "shared store GC did not finish");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn watchdog_cost_shared_tool_output_cleanup_is_once_per_canonical_store_per_pass() {
    let (base, registries) = shared_tool_output_store(67);
    let store = base.path().join("runner");
    #[cfg(not(unix))]
    let alias = store.join("..").join("runner");
    #[cfg(unix)]
    let alias = {
        let alias = base.path().join("runner-alias");
        std::os::unix::fs::symlink(&store, &alias).unwrap();
        alias
    };
    for registry in registries.iter().skip(1) {
        let mut roots = registry.inner.persisted_gc_storage.lock().unwrap();
        roots.clear();
        roots.insert(alias.clone());
    }
    let work = super::super::watchdog::run_cleanup(registries.iter().cloned());
    assert_eq!(work.registries, 67);
    assert_eq!(work.tool_output_walks, 1, "{work:?}");
    assert_eq!(work.gc_requests, 1, "{work:?}");
    assert_eq!(work.tool_output_remove_dirs, 0, "{work:?}");
    wait_for_shared_store_gc(&store);

    let work = super::super::watchdog::run_cleanup(registries.iter().cloned());
    assert_eq!(work.tool_output_walks, 1, "{work:?}");
    assert_eq!(work.gc_requests, 1, "{work:?}");
    assert_eq!(work.tool_output_remove_dirs, 0, "{work:?}");
    assert!(
        work.tool_output_read_dirs > 0,
        "the retained cursor resumes"
    );
    wait_for_shared_store_gc(&store);
}

#[test]
fn watchdog_cost_shared_tool_output_cleanup_collects_all_registry_stores() {
    let (first, mut registries) = shared_tool_output_store(1);
    let (second, others) = shared_tool_output_store(1);
    registries.extend(others);
    let work = super::super::watchdog::run_cleanup(registries);
    assert_eq!(work.registries, 2, "{work:?}");
    assert_eq!(work.tool_output_walks, 2, "{work:?}");
    assert_eq!(work.gc_requests, 2, "{work:?}");
    wait_for_shared_store_gc(&first.path().join("runner"));
    wait_for_shared_store_gc(&second.path().join("runner"));
}

/// Measures the calling thread only; persisted-task GC runs on a separate worker.
#[cfg(unix)]
#[test]
#[ignore = "measurement: 67 registries, 163 sessions, 217 retained files"]
fn watchdog_cost_shared_tool_output_cleanup_measurement() {
    let (base, registries) = shared_tool_output_store(67);
    let cpu = cleanup_phase_timing::cleanup_cpu_ns();
    let start = Instant::now();
    let work = super::super::watchdog::run_cleanup(registries.iter().cloned());
    let elapsed = start.elapsed();
    let cpu = cleanup_phase_timing::cleanup_cpu_ns() - cpu;
    eprintln!(
        "bash periodic cleanup elapsed_ms={:.3} cpu_ms={:.3} registries={} sessions=163 files=217 gc_requests={} tool_output_walks={} tool_output_read_dirs={} tool_output_remove_dirs={}",
        elapsed.as_secs_f64() * 1000.0, cpu as f64 / 1_000_000.0,
        work.registries, work.gc_requests, work.tool_output_walks,
        work.tool_output_read_dirs, work.tool_output_remove_dirs,
    );
    wait_for_shared_store_gc(&base.path().join("runner"));
}

#[test]
fn watchdog_cost_terminal_reply_ack_fences_a_late_completion_snapshot() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let (snapshot, paths) = fixture(storage.path(), "session", false, 0);
    registry
        .insert_rehydrated_task(snapshot.clone(), paths.clone(), true)
        .unwrap();
    registry.ack_terminal_result_for_session(&paths.task_id, "session");
    // Rendering may finish after the caller has already received a terminal
    // watch reply. Its pre-ack snapshot must not restore a notification afterward.
    registry.enqueue_completion_from_parts(
        &snapshot,
        None,
        Some(&paths),
        false,
        None,
        CompletionTokenPolicy::Count,
    );
    assert!(
        registry.drain_completions().is_empty(),
        "a late completion snapshot undid the reply acknowledgment"
    );
}

#[cfg(unix)]
#[test]
fn watchdog_cost_adopted_exit_with_refused_marker_still_settles() {
    let storage = tempfile::tempdir().unwrap();
    let registry = BgTaskRegistry::default();
    let mut child = std::process::Command::new("/bin/sleep")
        .arg("60")
        .spawn()
        .unwrap();
    let (mut metadata, paths) = fixture(storage.path(), "session", false, 0);
    metadata.mark_running(child.id(), child.id() as i32);
    metadata.finished_at = None;
    metadata.duration_ms = None;
    write_task_at(
        &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
        &metadata,
    )
    .unwrap();
    registry
        .insert_rehydrated_task(metadata, paths.clone(), true)
        .unwrap();
    let task = registry.task(&paths.task_id).unwrap();
    registry.poll_task(&task).unwrap();
    fs::remove_file(&paths.exit).unwrap();
    fs::create_dir(&paths.exit).unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    assert!(
        registry.poll_task(&task).is_err(),
        "a directory marker must be refused"
    );
    assert!(
        !task.is_running(),
        "a dead adopted process stayed running after its marker was refused"
    );
    assert_eq!(registry.drain_completions().len(), 1);
}

/// Poll the marker the way the watchdog does, returning the result and how
/// many full marker reads (the validated open-read-parse path) it took.
fn probe_once(
    paths: &TaskPaths,
    probe: &mut super::super::persistence::ExitMarkerProbe,
) -> (Option<super::super::persistence::ExitMarker>, usize) {
    work_counts::reset();
    let marker = super::super::persistence::poll_exit_marker(paths, probe).unwrap();
    (marker, work_counts::get().marker_reads)
}

/// Replace the marker by renaming a new file over it, the way atomic writers
/// publish it, so the path names a different file than the previous poll saw.
fn replace_marker(paths: &TaskPaths, content: &[u8]) {
    let staged = paths.io_dir.join("exit.staged");
    fs::write(&staged, content).unwrap();
    fs::rename(&staged, &paths.exit).unwrap();
}

#[test]
fn watchdog_cost_exit_marker_poll_sees_marker_that_appears_between_ticks() {
    use super::super::persistence::{ExitMarker, ExitMarkerProbe};
    let storage = tempfile::tempdir().unwrap();
    let (_, paths) = fixture(storage.path(), "session", false, 0);
    let mut probe = ExitMarkerProbe::default();

    // A running task's marker exists and is empty. The first poll does the
    // full read; later polls of the unchanged empty file do not.
    assert_eq!(probe_once(&paths, &mut probe), (None, 1));
    assert_eq!(probe_once(&paths, &mut probe), (None, 0));
    assert_eq!(probe_once(&paths, &mut probe), (None, 0));

    // The shell writes the status into the same file in place: seen next tick.
    fs::write(&paths.exit, b"0\n").unwrap();
    assert_eq!(
        probe_once(&paths, &mut probe),
        (Some(ExitMarker::Code(0)), 1)
    );

    // A missing marker costs no full read and is seen as soon as it appears.
    fs::remove_file(&paths.exit).unwrap();
    assert_eq!(probe_once(&paths, &mut probe), (None, 0));
    assert_eq!(probe_once(&paths, &mut probe), (None, 0));
    fs::write(&paths.exit, b"7").unwrap();
    assert_eq!(
        probe_once(&paths, &mut probe),
        (Some(ExitMarker::Code(7)), 1)
    );
}

#[test]
fn watchdog_cost_exit_marker_poll_retries_partial_marker() {
    use super::super::persistence::{ExitMarker, ExitMarkerProbe};
    let storage = tempfile::tempdir().unwrap();
    let (_, paths) = fixture(storage.path(), "session", false, 0);
    let mut probe = ExitMarkerProbe::default();
    assert_eq!(probe_once(&paths, &mut probe), (None, 1));

    // A marker caught mid-write is not a result, and is read again on every
    // poll rather than remembered, until it is complete.
    fs::write(&paths.exit, b"kil").unwrap();
    assert_eq!(probe_once(&paths, &mut probe), (None, 1));
    assert_eq!(probe_once(&paths, &mut probe), (None, 1));
    fs::write(&paths.exit, b"killed\n").unwrap();
    assert_eq!(
        probe_once(&paths, &mut probe),
        (Some(ExitMarker::Killed), 1)
    );
}

#[test]
fn watchdog_cost_exit_marker_poll_rereads_replaced_marker() {
    use super::super::persistence::{ExitMarker, ExitMarkerProbe};
    let storage = tempfile::tempdir().unwrap();
    let (_, paths) = fixture(storage.path(), "session", false, 0);
    let mut probe = ExitMarkerProbe::default();
    assert_eq!(probe_once(&paths, &mut probe), (None, 1));
    assert_eq!(probe_once(&paths, &mut probe), (None, 0));

    // Another empty file renamed over the marker is a different file: the
    // next poll validates it with a full read, then skips it again.
    // Windows exposes no stable file identity through `std`, and NTFS may
    // carry the old creation time over to a file renamed into the same name,
    // so only Unix can tell two empty files apart. Either way an empty marker
    // means no result.
    replace_marker(&paths, b"");
    let (marker, full_reads) = probe_once(&paths, &mut probe);
    assert_eq!(marker, None);
    #[cfg(unix)]
    assert_eq!(full_reads, 1, "a replaced empty marker was not re-read");
    #[cfg(not(unix))]
    let _ = full_reads;
    assert_eq!(probe_once(&paths, &mut probe), (None, 0));

    // An atomically published result is seen on the next poll.
    replace_marker(&paths, b"3\n");
    assert_eq!(
        probe_once(&paths, &mut probe),
        (Some(ExitMarker::Code(3)), 1)
    );
}

/// Per-tick cost of the watchdog's exit-marker check for N running tasks,
/// before (one full `read_exit_marker` per task, as `poll_task` did) and after
/// (`poll_task` with the probe). Prints read syscalls and bytes from
/// `/proc/self/io`, thread CPU time, and the module's own open/read counters.
/// Run with `--ignored --nocapture --test-threads=1` so no other test shares
/// the process-wide `/proc/self/io` counters.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement: prints per-tick exit-marker poll cost"]
fn watchdog_cost_exit_marker_poll_measurement() {
    fn proc_io() -> (u64, u64) {
        let text = fs::read_to_string("/proc/self/io").unwrap();
        let field = |name: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(name))
                .and_then(|value| value.trim().parse::<u64>().ok())
                .unwrap()
        };
        (field("syscr:"), field("rchar:"))
    }
    fn thread_cpu_micros() -> u64 {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) },
            0
        );
        let micros = |time: libc::timeval| time.tv_sec as u64 * 1_000_000 + time.tv_usec as u64;
        micros(usage.ru_utime) + micros(usage.ru_stime)
    }
    fn measure(ticks: usize, mut tick: impl FnMut()) -> String {
        tick();
        work_counts::reset();
        let (syscalls, bytes) = proc_io();
        let cpu = thread_cpu_micros();
        for _ in 0..ticks {
            tick();
        }
        let cpu = thread_cpu_micros() - cpu;
        let (syscalls_after, bytes_after) = proc_io();
        let counts = work_counts::get();
        let per = |value: u64| value as f64 / ticks as f64;
        format!(
            "read syscalls/tick={:.0} bytes read/tick={:.0} cpu/tick={:.0}us opens/tick={:.0} metadata reads/tick={:.0} marker reads/tick={:.0} stats/tick={:.0}",
            per(syscalls_after - syscalls),
            per(bytes_after - bytes),
            per(cpu),
            per(counts.opens as u64),
            per(counts.metadata_reads as u64),
            per(counts.marker_reads as u64),
            per(counts.stats as u64),
        )
    }
    const TICKS: usize = 20;
    for count in [10usize, 100, 500] {
        let storage = tempfile::tempdir().unwrap();
        let registry = BgTaskRegistry::default();
        let mut tasks = Vec::new();
        for _ in 0..count {
            // A PTY task restored after a restart has no runtime handle, so
            // every tick reaches the marker check (as every task does on
            // Windows). Its recorded child is this live test process.
            let (mut metadata, paths) = fixture(storage.path(), "session", false, 0);
            metadata.mode = BgMode::Pty;
            metadata.mark_running(std::process::id(), std::process::id() as i32);
            metadata.finished_at = None;
            metadata.duration_ms = None;
            write_task_at(
                &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
                &metadata,
            )
            .unwrap();
            registry
                .insert_rehydrated_task(metadata, paths.clone(), true)
                .unwrap();
            tasks.push(registry.task(&paths.task_id).unwrap());
        }
        let before = measure(TICKS, || {
            for task in &tasks {
                assert_eq!(read_exit_marker(&task.paths).unwrap(), None);
            }
        });
        let after = measure(TICKS, || {
            for task in &tasks {
                registry.poll_task(task).unwrap();
            }
        });
        assert!(tasks.iter().all(|task| task.is_running()));
        eprintln!("{count} running tasks, before: {before}");
        eprintln!("{count} running tasks, after:  {after}");
    }
}

/// Measure the current watchdog path, including terminal candidates retained
/// for a live process group. Trace the BEGIN/END windows with strace to exclude
/// fixture creation from syscall counts. Run alone with --ignored --nocapture
/// --test-threads=1; CPU is measured only on the calling thread.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "measurement: prints retained-terminal and running poll-pass cost"]
fn watchdog_cost_retained_terminal_poll_measurement() {
    fn cpu_micros() -> u64 {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::getrusage(libc::RUSAGE_THREAD, &mut usage) },
            0
        );
        let micros = |time: libc::timeval| time.tv_sec as u64 * 1_000_000 + time.tv_usec as u64;
        micros(usage.ru_utime) + micros(usage.ru_stime)
    }
    const PASSES: u64 = 200;
    for count in [100usize, 500] {
        for retained in [true, false] {
            let storage = tempfile::tempdir().unwrap();
            let registry = BgTaskRegistry::default();
            for _ in 0..count {
                let (mut metadata, paths) = fixture(storage.path(), "session", true, 0);
                metadata.mode = BgMode::Pty;
                metadata.child_pid = Some(std::process::id());
                metadata.pgid = Some(unsafe { libc::getpgrp() });
                if retained {
                    metadata.sandbox_temp_dir = Some(storage.path().join("scratch"));
                    fs::write(&paths.exit, b"0\n").unwrap();
                } else {
                    metadata.mark_running(std::process::id(), unsafe { libc::getpgrp() });
                    metadata.finished_at = None;
                    metadata.duration_ms = None;
                }
                write_task_at(
                    &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
                    &metadata,
                )
                .unwrap();
                registry
                    .insert_rehydrated_task(metadata, paths, true)
                    .unwrap();
            }
            let mut awaiting = HashMap::new();
            let mut pass = || {
                super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut awaiting)
            };
            pass();
            assert_eq!(registry.running_tasks().len(), count);
            let kind = if retained {
                "retained_terminal"
            } else {
                "running"
            };
            work_counts::reset();
            eprintln!("WATCHDOG_MEASUREMENT_BEGIN tasks={count} kind={kind} passes={PASSES}");
            let cpu = cpu_micros();
            for _ in 0..PASSES {
                pass();
            }
            let cpu = cpu_micros() - cpu;
            eprintln!("WATCHDOG_MEASUREMENT_END");
            let counts = work_counts::get();
            let per = |value: usize| value as f64 / PASSES as f64;
            eprintln!("tasks={count} kind={kind} cpu_us/pass={:.2} opens/pass={:.0} metadata_reads/pass={:.0} marker_reads/pass={:.0} stats/pass={:.0}",
                cpu as f64 / PASSES as f64, per(counts.opens), per(counts.metadata_reads),
                per(counts.marker_reads), per(counts.stats));
            if !retained {
                assert_eq!(counts.metadata_reads, 0, "running control resolved layouts");
                assert_eq!(
                    counts.marker_reads, 0,
                    "running control re-read empty markers"
                );
                assert_eq!(counts.stats, count * PASSES as usize);
            }
        }
    }
}

/// Run alone with --ignored --nocapture --test-threads=1. Measure calling-thread
/// CPU for one minute's timer work: 120 watchdog passes, one finished-task
/// cleanup, and one persisted GC pass. Setup and final store teardown are excluded.
#[cfg(unix)]
#[test]
#[ignore = "measurement: 20,000 finished bundles and 20 running tasks"]
fn watchdog_cost_large_store_maintenance_measurement() {
    fn cpu_us() -> u64 {
        let mut time: libc::timespec = unsafe { std::mem::zeroed() };
        assert_eq!(
            unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
            0
        );
        time.tv_sec as u64 * 1_000_000 + time.tv_nsec as u64 / 1_000
    }
    let base = tempfile::tempdir().unwrap();
    let storage = base.path().join("opencode");
    fs::create_dir(&storage).unwrap();
    let (registry, db, _) = tests::registry_with_db_and_frames(base.path());
    for index in 0..20_000 {
        let (metadata, paths) = fixture(&storage, "history", true, 2);
        crate::db::bash_tasks::upsert_bash_task(
            &db.lock().unwrap(),
            &metadata.to_bash_task_row("opencode", &paths).unwrap(),
        )
        .unwrap();
        registry
            .insert_rehydrated_task(metadata, paths, true)
            .unwrap();
        if index % 2_000 == 0 {
            eprintln!("seeded {index}/20000 finished bundles");
        }
    }
    for _ in 0..20 {
        let (mut metadata, paths) = fixture(&storage, "running", false, 0);
        metadata.mode = BgMode::Pty;
        metadata.mark_running(std::process::id(), unsafe { libc::getpgrp() });
        metadata.finished_at = None;
        metadata.duration_ms = None;
        write_task_at(
            &resolve_task_layout(&paths.session_dir, &paths.task_id).unwrap(),
            &metadata,
        )
        .unwrap();
        registry
            .insert_rehydrated_task(metadata, paths, true)
            .unwrap();
    }
    assert_eq!(registry.running_tasks().len(), 20);
    let mut awaiting = HashMap::new();
    let start = cpu_us();
    for _ in 0..120 {
        super::super::watchdog::run_pass(&registry, WatchdogPassCause::Tick, &mut awaiting);
    }
    eprintln!("MAINTENANCE watchdog cpu_us/min={}", cpu_us() - start);
    let start = cpu_us();
    // Do not age out the registry history: this isolates periodic bookkeeping.
    registry.cleanup_finished(Duration::from_secs(365 * 24 * 60 * 60));
    eprintln!(
        "MAINTENANCE aft-bash-cleanup cpu_us/min={}",
        cpu_us() - start
    );
    work_counts::reset();
    let start = cpu_us();
    let removed = registry.maybe_gc_persisted(&storage).unwrap();
    eprintln!(
        "MAINTENANCE aft-bash-task-gc cpu_us/min={} removed={} counts={:?}",
        cpu_us() - start,
        removed,
        work_counts::get()
    );
    // These fixtures use the harness PID for read-only liveness checks only.
    registry.detach();
}

/// One scheduled minute has one cleanup pass. Measure that pass's calling-thread
/// CPU, excluding fixture setup and the separate persisted-GC worker. Run alone
/// with --ignored --nocapture --test-threads=1.
#[cfg(unix)]
#[test]
#[ignore = "measurement: 154,000 terminal rows/tasks, 1,200 saved bundles"]
fn watchdog_cost_live_shaped_cleanup_measurement() {
    const TASKS: usize = 154_000;
    const SAVED: usize = 1_200;
    let base = tempfile::tempdir().unwrap();
    let storage = base.path().join("opencode");
    fs::create_dir(&storage).unwrap();
    let registry = BgTaskRegistry::default();
    let mut db = crate::db::open(&base.path().join("aft.db")).unwrap();
    let transaction = db.transaction().unwrap();
    for index in 0..TASKS {
        let session = format!("history-{}", index % SAVED);
        let (metadata, paths) = if index < SAVED {
            fixture(&storage, &session, false, 0)
        } else {
            // Model bundles already collected from disk while terminal history
            // remains in a long-lived registry and its DB mirror.
            let task_id = format!("bash-{:016x}", index);
            let mut paths =
                super::super::persistence::task_paths(&storage, &session, &task_id).unwrap();
            paths.layout = super::super::persistence::TaskLayout::Directory;
            paths.dir = paths.session_dir.join(&task_id);
            paths.io_dir = paths.dir.join("io");
            paths.control_dir = paths.dir.join("control");
            paths.json = paths.control_dir.join("metadata.json");
            paths.stdout = paths.io_dir.join("stdout");
            paths.stderr = paths.io_dir.join("stderr");
            paths.exit = paths.io_dir.join("exit");
            paths.pipeline_status = paths.io_dir.join("pipeline-status");
            paths.pty = paths.io_dir.join("pty");
            paths.sandbox_unavailable = paths.io_dir.join("sandbox-unavailable");
            paths.command = paths.control_dir.join("command.sh");
            paths.wrapper = paths.control_dir.join("wrapper.sh");
            paths.environment = paths.control_dir.join("environment");
            paths.manifest = paths.control_dir.join("manifest");
            paths.sandbox_profile = paths.control_dir.join("sandbox-profile");
            let mut metadata = PersistedTask::starting(
                task_id,
                session.clone(),
                "cleanup-fixture".into(),
                base.path().into(),
                Some(base.path().into()),
                None,
                true,
                false,
            );
            metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
            (metadata, paths)
        };
        crate::db::bash_tasks::upsert_bash_task(
            &transaction,
            &metadata.to_bash_task_row("opencode", &paths).unwrap(),
        )
        .unwrap();
        registry
            .insert_rehydrated_task(metadata, paths, true)
            .unwrap();
        if index < SAVED {
            let scratch = base.path().join("scratch").join(index.to_string());
            fs::create_dir_all(&scratch).unwrap();
            registry.retain_scratch(
                &format!("retained-{index}"),
                scratch,
                unix_millis() + 3_600_000,
            );
        }
        if index % 10_000 == 0 {
            eprintln!("cleanup fixture: {index}/{TASKS}");
        }
    }
    transaction.commit().unwrap();
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM bash_tasks", [], |row| {
            aft_base::private_storage::sqlite_integer::read_usize(row, 0)
        })
        .unwrap(),
        TASKS
    );
    registry.set_harness(Harness::Opencode);
    registry.set_db_pool(Arc::new(crate::db::DbMutex::new(db)));
    registry
        .inner
        .persisted_gc_storage
        .lock()
        .unwrap()
        .insert(storage.clone());
    // Finish scratch size discovery before measuring an idle pass.
    for _ in 0..(SAVED / 64 + 1) {
        registry.sweep_retained_scratch();
    }
    assert_eq!(registry.inner.tasks.lock().unwrap().len(), TASKS);
    let worker = std::thread::Builder::new().name("aft-bash-cleanup".into()).spawn(move || {
        fn phase(label: &str, work: impl FnOnce()) -> u64 {
            let cpu = cleanup_phase_timing::cleanup_cpu_ns();
            let wall = Instant::now();
            work();
            let ns = cleanup_phase_timing::cleanup_cpu_ns() - cpu;
            eprintln!("CLEANUP {label} cpu_us={:.3} wall_us={:.3}", ns as f64 / 1_000.0, wall.elapsed().as_secs_f64() * 1_000_000.0);
            ns
        }
        work_counts::reset();
        cleanup_phase_timing::begin();
        let speech = phase("speech_sweep", crate::gh_shim_speech::start_view::sweep_queued);
        let scratch = phase("scratch_sweep", || registry.sweep_retained_scratch());
        let finished = phase("finished_total", || registry.cleanup_finished(super::super::watchdog::FINISHED_RETENTION));
        let gc = phase("gc_request", || BgTaskRegistry::request_recurring_persisted_gc(std::slice::from_ref(&registry)));
        let total = speech + scratch + finished + gc;
        let (queue, images) = cleanup_phase_timing::finish();
        eprintln!("CLEANUP tasks={TASKS} saved={SAVED} rows={TASKS} queue_drain_us={:.3} images_us={:.3} retention_and_lookup_us={:.3} image_stats={} total_cpu_us/min={:.3}", queue as f64 / 1_000.0, images as f64 / 1_000.0, (finished - queue - images) as f64 / 1_000.0, work_counts::get().stats, total as f64 / 1_000.0);
        let deadline = Instant::now() + Duration::from_secs(60);
        while persisted_gc_slots().lock().unwrap().values().any(|slot| slot.running) {
            assert!(Instant::now() < deadline, "persisted GC did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
        // Real scheduler time, not a shortened timer: terminal events and their
        // wake sends must not turn the 60-second cleanup into per-event work.
        let before = super::super::watchdog::cleanup_pass_counts_for_test();
        registry.start_watchdog();
        let wall = Instant::now();
        for _ in 0..33 {
            std::thread::sleep(Duration::from_secs(2));
            let task = metadata_persistence_running_task(&storage, &registry);
            registry.finalize_from_marker(&task, ExitMarker::Code(0), None).unwrap();
            let _ = registry.inner.wake_tx.try_send(());
        }
        let after = super::super::watchdog::cleanup_pass_counts_for_test();
        eprintln!("CLEANUP frequency elapsed_s={:.3} finishing_tasks=33 started={} completed={}", wall.elapsed().as_secs_f64(), after.0 - before.0, after.1 - before.1);
        assert_eq!(after.0 - before.0, 1);
        assert_eq!(after.1 - before.1, 1);
        phase("detach", || registry.detach());
        while persisted_gc_slots().lock().unwrap().values().any(|slot| slot.running) {
            assert!(Instant::now() < deadline + Duration::from_secs(120), "persisted GC did not finish after frequency measurement");
            std::thread::sleep(Duration::from_millis(10));
        }
        // The cleanup worker can be the last owner after a project detaches.
        // Keep full-history destruction separate from periodic pass CPU.
        phase("last_registry_drop", || drop(registry));
    }).unwrap();
    worker.join().unwrap();
}

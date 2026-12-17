use super::*;
use crate::bash_background::gc_memo;
use crate::bash_background::persistence::{session_tasks_dir, TaskLayout};

const SESSIONS: usize = 1_400;
const DIRECTORY_TASKS: usize = 390;
const FLAT_TASKS: usize = 2_162;
const FILES: usize = DIRECTORY_TASKS * 5 + FLAT_TASKS * 4;

fn saved_history(storage: &Path) -> Vec<(PersistedTask, TaskPaths)> {
    let modified = filetime::FileTime::from_unix_time(1_800_000_000 - 2 * 86_400, 0);
    let mut samples = Vec::new();
    for index in 0..DIRECTORY_TASKS + FLAT_TASKS {
        let directory = index < DIRECTORY_TASKS;
        let session = if directory {
            index
        } else {
            DIRECTORY_TASKS + (index - DIRECTORY_TASKS) % (SESSIONS - DIRECTORY_TASKS)
        };
        let session = format!("history-{session}");
        let id = format!("bash-{index:016x}");
        let dir = session_tasks_dir(storage, &session);
        let mut metadata = PersistedTask::starting(
            id.clone(),
            session,
            "history".into(),
            storage.to_path_buf(),
            Some(storage.to_path_buf()),
            None,
            false,
            false,
        );
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        metadata.completion_delivered = false;
        metadata.finished_at = Some(modified.unix_seconds() as u64 * 1_000);

        let (json, stdout, stderr, exit) = if directory {
            let control = dir.join(&id).join("control");
            let io = dir.join(&id).join("io");
            fs::create_dir_all(&control).unwrap();
            fs::create_dir_all(&io).unwrap();
            fs::write(io.join("stdout.cut"), b"0 8 20\n").unwrap();
            (
                control.join("metadata.json"),
                io.join("stdout"),
                io.join("stderr"),
                io.join("exit"),
            )
        } else {
            fs::create_dir_all(&dir).unwrap();
            (
                dir.join(format!("{id}.json")),
                dir.join(format!("{id}.stdout")),
                dir.join(format!("{id}.stderr")),
                dir.join(format!("{id}.exit")),
            )
        };
        fs::write(&json, serde_json::to_vec(&metadata).unwrap()).unwrap();
        filetime::set_file_mtime(&json, modified).unwrap();
        fs::write(stdout, b"retained\n").unwrap();
        fs::write(stderr, b"").unwrap();
        fs::write(exit, b"0\n").unwrap();
        if index == 0 || index == DIRECTORY_TASKS {
            let paths = resolve_task_layout(&dir, &id).unwrap().paths;
            samples.push((metadata, paths));
        }
    }
    samples
}

fn open_attempts(counts: work_counts::Counts) -> usize {
    counts.opens + counts.private_directory_opens + counts.session_lock_opens
}

fn sweep_lap(registry: &BgTaskRegistry, storage: &Path, lap: u64) {
    let root = canonicalized_path(&storage.join("bash-tasks"));
    let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    let mut opens = Vec::new();
    let mut session_locks = 0;
    let mut metadata_reads = 0;
    loop {
        work_counts::reset();
        assert_eq!(
            registry.gc_persisted_with_clock(storage, || now, true),
            Ok(0)
        );
        let counts = work_counts::get();
        opens.push(open_attempts(counts));
        session_locks += counts.session_lock_opens;
        metadata_reads += counts.metadata_reads;
        let health = gc_memo::persisted_gc_health_for(&root).unwrap();
        assert_eq!(health.last_error, None);
        if health.laps_completed == lap {
            assert_eq!(health.remembered_tasks, DIRECTORY_TASKS + FLAT_TASKS);
            break;
        }
        assert!(opens.len() < 256, "GC did not finish its lap");
    }
    eprintln!(
        "store sweeps GC lap {lap}: {} slices, {} opens total, {}..={} opens/slice, {session_locks} session locks, {metadata_reads} metadata reads",
        opens.len(),
        opens.iter().sum::<usize>(),
        opens.iter().min().unwrap(),
        opens.iter().max().unwrap(),
    );
    // At most the session resumed at a slice boundary can have no entry to
    // check (if the preceding slice consumed its last entry but not its EOF).
    assert!(session_locks <= opens.len(), "fenced nonempty sessions");
    if lap == 2 {
        assert_eq!(metadata_reads, 0, "reopened retained metadata");
        // One discovery open per session plus the root, and up to four fence
        // opens and one quarantine-root open per slice on Linux.
        assert!(opens.iter().sum::<usize>() <= SESSIONS + 1 + 5 * opens.len());
    }
}

#[test]
fn bash_task_store_sweeps_count_opens_at_fleet_shape() {
    let storage = tempfile::tempdir().unwrap();
    let samples = saved_history(storage.path());
    let registry = BgTaskRegistry::default();
    eprintln!("store sweeps fixture: {SESSIONS} sessions, {FILES} files");
    sweep_lap(&registry, storage.path(), 1);
    sweep_lap(&registry, storage.path(), 2);

    for (metadata, paths) in samples {
        let id = metadata.task_id.clone();
        let session = metadata.session_id.clone();
        registry
            .insert_rehydrated_task(metadata, paths.clone(), true)
            .unwrap();
        work_counts::reset();
        let page = registry
            .read_artifact_page(&id, &session, TaskArtifact::Stdout, 0)
            .unwrap();
        let counts = work_counts::get();
        eprintln!(
            "store sweeps {:?} page: {} opens, {} metadata reads",
            paths.layout,
            open_attempts(counts),
            counts.metadata_reads
        );
        let directory = paths.layout == TaskLayout::Directory;
        assert_eq!(counts.metadata_reads, 1, "resolved the artifact twice");
        // Windows reopens the pinned parent to verify its identity before and
        // after each path-based child open. The missing alternate layout only
        // reaches the first check. Unix opens relative to the parent handle.
        let expected_opens = match (cfg!(windows), paths.layout) {
            (true, TaskLayout::Directory) => 21,
            (true, TaskLayout::Flat) => 12,
            (false, TaskLayout::Directory) => 8,
            (false, TaskLayout::Flat) => 5,
        };
        assert_eq!(open_attempts(counts), expected_opens);
        assert_eq!(page.removed_prefix, if directory { 8 } else { 0 });
        assert_eq!(page.bytes, b"retained\n");
        assert_eq!(page.next_offset, 9);
        assert!(!page.has_more);

        work_counts::reset();
        let task = resolve_task_layout(&paths.session_dir, &id).unwrap();
        assert!(read_task_at(&task).unwrap().is_terminal());
        eprintln!(
            "store sweeps {:?} saved metadata (resolve and read): {} opens",
            paths.layout,
            open_attempts(work_counts::get())
        );
    }
    work_counts::reset();
    registry.cleanup_finished(Duration::from_secs(86_400));
    assert_eq!(open_attempts(work_counts::get()), 0);
}

/// Run alone with --ignored --nocapture. The synthetic store has the sampled
/// session and task counts, with most metadata less than 24 hours old (and
/// therefore ineligible for deletion). The older results are undelivered.
/// Setup and teardown are untimed.
#[cfg(unix)]
#[test]
#[ignore = "measurement: 26,220 saved task directories in 726 sessions"]
fn scheduled_gc_fleet_cost_measurement() {
    const TASKS: usize = 26_220;
    const SESSIONS: usize = 726;
    const RECENT: usize = 25_157;
    let storage = tempfile::tempdir().unwrap();
    let root = storage.path().join("bash-tasks");
    let now = SystemTime::now();
    for index in 0..TASKS {
        let session = format!("fleet-{}", index % SESSIONS);
        let id = format!("bash-{index:016x}");
        let dir = session_tasks_dir(storage.path(), &session).join(&id);
        let control = dir.join("control");
        fs::create_dir_all(&control).unwrap();
        fs::create_dir(dir.join("io")).unwrap();
        let age_hours = if index < RECENT { 2 } else { 48 };
        let time = now - Duration::from_secs(age_hours * 3600);
        let mut metadata = PersistedTask::starting(
            id,
            session,
            "true".into(),
            storage.path().into(),
            Some(storage.path().into()),
            None,
            false,
            false,
        );
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        metadata.completion_delivered = false;
        metadata.finished_at = Some(time.duration_since(UNIX_EPOCH).unwrap().as_millis() as u64);
        let json = control.join("metadata.json");
        fs::write(&json, serde_json::to_vec(&metadata).unwrap()).unwrap();
        filetime::set_file_mtime(json, filetime::FileTime::from_system_time(time)).unwrap();
    }
    let root = canonicalized_path(&root);
    let registry = BgTaskRegistry::default();
    let tick = Instant::now();
    let mut minute = 0;
    for (lap, name) in [(1, "cold"), (2, "warm"), (3, "deep audit")] {
        if lap == 3 {
            // Move past the shallow interval without aging the fixtures.
            minute += 60;
        }
        let first = minute;
        let mut totals = [0; 5];
        let mut cpu_ns = 0;
        let mut wall_ns = 0;
        loop {
            work_counts::reset();
            let wall = Instant::now();
            let cpu = cleanup_phase_timing::cleanup_cpu_ns();
            assert_eq!(
                registry.scheduled_gc_persisted(
                    storage.path(),
                    tick + Duration::from_secs(minute * 60),
                    || now
                ),
                Ok(0)
            );
            cpu_ns += cleanup_phase_timing::cleanup_cpu_ns() - cpu;
            wall_ns += wall.elapsed().as_nanos();
            minute += 1;
            let counts = work_counts::get();
            for (total, count) in totals.iter_mut().zip([
                counts.gc_entries,
                open_attempts(counts),
                counts.stats,
                counts.metadata_opens,
                counts.metadata_reads,
            ]) {
                *total += count;
            }
            if gc_memo::persisted_gc_health_for(&root)
                .unwrap()
                .laps_completed
                >= lap
            {
                break;
            }
            assert!(minute - first < 300, "did not finish {name} lap");
        }
        let passes = minute - first;
        eprintln!("fleet GC {name}: {passes} passes, {:.1} µs CPU per pass, {:.1} µs wall per pass, lap totals [dir entries, open attempts, stats, metadata opens, metadata reads]={totals:?}", cpu_ns as f64 / (1000. * passes as f64), wall_ns as f64 / (1000. * passes as f64));
    }
}

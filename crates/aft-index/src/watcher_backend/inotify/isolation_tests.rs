use super::*;
use crate::watcher_filter::{self, WatcherDispatchEvent, WatcherFilterConfig, WatcherThreadHandle};

fn start(
    root: &Path,
    pause: Option<mpsc::Sender<(native::ReadPause, Arc<AtomicU64>)>>,
) -> (
    WatcherThreadHandle,
    crossbeam_channel::Receiver<WatcherDispatchEvent>,
) {
    let root = root.to_path_buf();
    let stop = Arc::new(AtomicBool::new(false));
    let filter_stop = stop.clone();
    let filter = Arc::new(watcher_filter::SharedFilterWorker::default());
    let attach_filter = filter.clone();
    let (dispatch, events) = watcher_filter::watcher_dispatch_channel();
    let (ready, attached) = mpsc::channel();
    let join = thread::spawn(move || {
        let matcher = SharedGitignore::default();
        let generation = Arc::new(AtomicU64::new(0));
        watcher_filter::run_shared_watcher(
            WatcherFilterConfig::new(root, None),
            vec![],
            matcher.clone(),
            generation.clone(),
            dispatch,
            filter_stop,
            move |root, extra, tx| {
                let mut pause = pause;
                let result = ProjectWatcher::create_with_watch(
                    root,
                    extra,
                    tx,
                    matcher,
                    generation,
                    move |watcher, path| {
                        if let Some(pause) = pause.take() {
                            pause.send(watcher.pause_reads()).unwrap();
                        }
                        watcher.watch(path, RecursiveMode::NonRecursive)
                    },
                );
                ready.send(result.is_ok()).unwrap();
                result
            },
            &attach_filter,
        );
    });
    let mut runtime = WatcherThreadHandle::new(stop, join);
    runtime.set_shared_worker(filter);
    assert!(attached.recv_timeout(Duration::from_secs(10)).unwrap());
    (runtime, events)
}

fn quiet_edit(
    root: &Path,
    events: &crossbeam_channel::Receiver<WatcherDispatchEvent>,
    index: u32,
) -> Duration {
    let path = root.join(format!("quiet-{index}.rs"));
    let cookie = root.join(format!(".aft-cookie-123-{index}"));
    let started = Instant::now();
    std::fs::write(&path, "fn quiet_edit() {}\n").unwrap();
    std::fs::write(&cookie, []).unwrap();
    let deadline = started + Duration::from_secs(5);
    let mut edit = false;
    loop {
        match events
            .recv_deadline(deadline)
            .expect("quiet root reached its publication marker")
        {
            WatcherDispatchEvent::Paths(paths)
            | WatcherDispatchEvent::ContentOnlyPaths(paths)
            | WatcherDispatchEvent::PathsWithRemovals { paths, .. } => {
                edit |= paths.contains(&path)
            }
            WatcherDispatchEvent::CookieObserved(seen) if seen == cookie => {
                assert!(edit, "publication marker overtook the quiet edit");
                return started.elapsed();
            }
            WatcherDispatchEvent::RescanRequired(reason) => {
                panic!("quiet root lost events: {reason:?}")
            }
            WatcherDispatchEvent::Error(error) => panic!("quiet watcher: {error}"),
            _ => {}
        }
    }
}

#[test]
fn an_overflowing_kernel_queue_does_not_delay_or_drop_another_roots_edit() {
    let hot = tempfile::tempdir().unwrap();
    let quiet = tempfile::tempdir().unwrap();
    let hot_path = hot.path().canonicalize().unwrap();
    let quiet_path = quiet.path().canonicalize().unwrap();
    let (tx, pause) = mpsc::channel();
    let (hot_runtime, hot_events) = start(&hot_path, Some(tx));
    let (quiet_runtime, quiet_events) = start(&quiet_path, None);

    let (pause, overflows) = pause.recv_timeout(Duration::from_secs(5)).unwrap();
    let limit: usize = std::fs::read_to_string("/proc/sys/fs/inotify/max_queued_events")
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    for index in 0..=limit {
        std::fs::File::create(hot_path.join(format!("burst-{index}.rs"))).unwrap();
    }
    let paused = quiet_edit(&quiet_path, &quiet_events, 1);
    drop(pause);
    let draining = quiet_edit(&quiet_path, &quiet_events, 2);

    let deadline = Instant::now() + Duration::from_secs(15);
    while !matches!(
        hot_events
            .recv_deadline(deadline)
            .expect("hot loss was reported"),
        WatcherDispatchEvent::RescanRequired(_)
    ) {}
    while overflows.load(Ordering::Relaxed) == 0 {
        assert!(
            Instant::now() < deadline,
            "hot kernel queue never reported overflow"
        );
        thread::sleep(Duration::from_millis(5));
    }
    assert!(quiet_events
        .try_iter()
        .all(|event| !matches!(event, WatcherDispatchEvent::RescanRequired(_))));
    eprintln!("max_queued_events={limit} portion_bytes={} quiet_with_hot_paused={paused:?} quiet_with_hot_draining={draining:?}", native::READ_BYTES);
    hot_runtime.shutdown_and_join();
    quiet_runtime.shutdown_and_join();
}

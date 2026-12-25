use super::{Arc, AtomicBool, HashMap, Ordering, Path, ProjectRootId, RootMeta};

#[derive(Clone, Copy, Debug)]
pub(super) enum Observation {
    Present,
    Absent,
    Unknown,
}

/// Completed directory checks. A failed stat is evidence of deletion only
/// if the filesystem explicitly reports that the path does not exist.
#[derive(Clone, Debug, Default)]
pub(super) struct RootPresence {
    /// Increases with every probe; zero means no probe has finished.
    pub(super) generation: u64,
    pub(super) observations: HashMap<ProjectRootId, Observation>,
}

impl RootPresence {
    pub(super) fn probe<'a>(
        generation: u64,
        roots: impl IntoIterator<Item = &'a ProjectRootId>,
    ) -> Self {
        Self::probe_with(generation, roots, |path| path.metadata().map(drop))
    }

    pub(super) fn probe_with<'a>(
        generation: u64,
        roots: impl IntoIterator<Item = &'a ProjectRootId>,
        mut stat: impl FnMut(&Path) -> std::io::Result<()>,
    ) -> Self {
        let observations = roots
            .into_iter()
            .map(|root| {
                let observed = match stat(root.as_path()) {
                    Ok(()) => Observation::Present,
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                        Observation::Absent
                    }
                    Err(_) => Observation::Unknown,
                };
                (root.clone(), observed)
            })
            .collect();
        Self {
            generation,
            observations,
        }
    }

    /// Ends the watcher threads of folders found missing. Each looks for itself
    /// before it stops, and a folder that could not be looked at counts as
    /// present.
    fn wake_watchers_of_missing_roots(&self) {
        let present = self
            .observations
            .iter()
            .map(|(root, observed)| (root.as_path(), !matches!(observed, Observation::Absent)))
            .collect::<HashMap<_, _>>();
        aft_engine::watcher_filter::root_checks::wake_watchers_of_missing_roots(|path| {
            present.get(path).copied()
        });
    }

    /// A transient miss (including atomic directory replacement) does not
    /// justify reclaim. Unknown checks interrupt the proof; reusing the same
    /// completed probe on another sweep does not count as a new check.
    pub(super) fn update_absence(&self, root: &ProjectRootId, meta: &mut RootMeta) -> bool {
        if self.generation > meta.presence_generation_seen {
            if let Some(observation) = self.observations.get(root) {
                meta.presence_generation_seen = self.generation;
                meta.consecutive_missing_sweeps = match observation {
                    Observation::Absent => meta.consecutive_missing_sweeps.saturating_add(1),
                    Observation::Present | Observation::Unknown => 0,
                };
            }
        }
        meta.consecutive_missing_sweeps > 0
    }
}

/// How often the daemon looks whether its project folders still exist. The
/// watcher threads rely on it and have no timer for it of their own.
const ROOT_PRESENCE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

/// Runs directory checks off the frame loop, at most one at a time and at
/// most once per [`ROOT_PRESENCE_INTERVAL`].
pub(super) struct RootPresenceProbe {
    latest: Arc<parking_lot::Mutex<Arc<RootPresence>>>,
    in_flight: Arc<AtomicBool>,
    pub(super) next_generation: u64,
    seen_generation: u64,
    next_at: tokio::time::Instant,
    /// Hands the next check to the thread, which ends with this sender.
    checks: Option<std::sync::mpsc::Sender<(u64, Vec<ProjectRootId>)>>,
}

impl RootPresenceProbe {
    pub(super) fn new() -> Self {
        Self {
            latest: Arc::default(),
            in_flight: Arc::new(AtomicBool::new(false)),
            next_generation: 0,
            seen_generation: 0,
            next_at: tokio::time::Instant::now(),
            checks: None,
        }
    }

    /// Publication in progress reads as no new observation, never a miss.
    pub(super) fn latest(&mut self) -> Arc<RootPresence> {
        let Some(presence) = self.latest.try_lock() else {
            return Arc::default();
        };
        self.seen_generation = presence.generation;
        Arc::clone(&presence)
    }

    /// A probe stuck on a hung filesystem only delays deletion detection.
    /// Roots whose idle artifacts are already evicted are not probed; their
    /// watchers ended with the eviction.
    pub(super) fn request(&mut self, live_roots: &HashMap<ProjectRootId, RootMeta>) {
        let now = tokio::time::Instant::now();
        if now < self.next_at || self.in_flight.load(Ordering::Acquire) {
            return;
        }
        self.next_at = now + ROOT_PRESENCE_INTERVAL;
        let roots: Vec<_> = live_roots
            .iter()
            .filter(|(_, meta)| !meta.idle_artifacts_evicted)
            .map(|(root, _)| root.clone())
            .collect();
        // Do not overwrite a finished sample before it has been read: an
        // unknown sample between two misses must interrupt deletion proof.
        if roots.is_empty()
            || self.seen_generation != self.next_generation
            || self.in_flight.swap(true, Ordering::AcqRel)
        {
            return;
        }
        let generation = self.next_generation + 1;
        // A thread that ended took its receiver along, so the next request
        // starts another.
        let sent = self
            .checks
            .take()
            .or_else(|| self.start_thread())
            .is_some_and(|checks| {
                let sent = checks.send((generation, roots)).is_ok();
                self.checks = sent.then_some(checks);
                sent
            });
        if sent {
            self.next_generation = generation;
        } else {
            self.in_flight.store(false, Ordering::Release);
        }
    }

    fn start_thread(&self) -> Option<std::sync::mpsc::Sender<(u64, Vec<ProjectRootId>)>> {
        let (checks, requests) = std::sync::mpsc::channel::<(u64, Vec<ProjectRootId>)>();
        let latest = Arc::clone(&self.latest);
        let in_flight = Arc::clone(&self.in_flight);
        std::thread::Builder::new()
            .name("aft-root-presence".to_owned())
            .spawn(move || {
                for (generation, roots) in requests {
                    let presence = Arc::new(RootPresence::probe(generation, &roots));
                    *latest.lock() = Arc::clone(&presence);
                    presence.wake_watchers_of_missing_roots();
                    in_flight.store(false, Ordering::Release);
                }
            })
            .ok()
            .map(|_| checks)
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::test_root;
    use super::*;
    use crate::watcher_filter::{
        run_watcher_thread, watcher_dispatch_channel, WatcherDispatchEvent, WatcherFilterConfig,
    };
    use std::sync::atomic::AtomicU64;
    use std::time::{Duration, Instant};

    const LONG: Duration = Duration::from_secs(60);

    /// Asks for a check now, whenever the last one was, and waits for it.
    fn check(probe: &mut RootPresenceProbe, live_roots: &HashMap<ProjectRootId, RootMeta>) {
        let generation = probe.next_generation + 1;
        probe.next_at = tokio::time::Instant::now();
        probe.request(live_roots);
        assert_eq!(probe.next_generation, generation);
        let deadline = Instant::now() + LONG;
        while probe.latest().generation != generation || probe.in_flight.load(Ordering::Acquire) {
            assert!(Instant::now() < deadline, "the check never ended");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn live(root: &ProjectRootId) -> HashMap<ProjectRootId, RootMeta> {
        HashMap::from([(root.clone(), RootMeta::new(Instant::now()))])
    }

    /// The watcher thread of a daemon has no timer, so nothing but the
    /// daemon's own check ends it when the system reports no event.
    #[test]
    fn a_deleted_checkout_ends_its_watcher_thread() {
        let (dir, root) = test_root("deleted-watched");
        let path = root.as_path().to_path_buf();
        let (dispatch, dispatched) = watcher_dispatch_channel();
        let (attached_tx, attached) = std::sync::mpsc::channel();
        let thread = std::thread::spawn({
            let config =
                WatcherFilterConfig::new(path.clone(), None).with_root_checked_by_daemon(true);
            move || {
                run_watcher_thread(
                    config,
                    Vec::new(),
                    Arc::default(),
                    Arc::new(AtomicU64::new(0)),
                    dispatch,
                    Arc::new(AtomicBool::new(false)),
                    // Keeps the native channel open without reporting anything.
                    move |_, _, events| {
                        attached_tx.send(()).unwrap();
                        Ok::<_, std::io::Error>(events)
                    },
                );
            }
        });
        attached.recv_timeout(LONG).unwrap();
        let mut probe = RootPresenceProbe::new();
        let live_roots = live(&root);
        check(&mut probe, &live_roots);
        assert!(dispatched.is_empty(), "the folder is still there");

        drop(dir);
        std::fs::remove_dir_all(&path).ok();
        assert!(!path.exists());
        let deadline = Instant::now() + LONG;
        while dispatched.is_empty() {
            assert!(Instant::now() < deadline, "the watcher was never told");
            // The first check can come before the thread is ready for it.
            check(&mut probe, &live_roots);
        }
        assert_eq!(
            dispatched.try_recv().unwrap(),
            WatcherDispatchEvent::RootDeleted
        );
        thread.join().unwrap();
    }

    #[test]
    fn checks_share_one_thread_and_keep_their_distance() {
        let (_dir, root) = test_root("checked-often");
        let live_roots = live(&root);
        let mut probe = RootPresenceProbe::new();
        check(&mut probe, &live_roots);
        let distance = probe.next_at - tokio::time::Instant::now();
        assert!(distance > Duration::from_secs(1), "{distance:?}");
        probe.request(&live_roots);
        assert_eq!(probe.next_generation, 1, "too early for another check");
        // The thread takes the checks from one channel. A new thread would
        // come with a channel of its own.
        let before = Arc::strong_count(&probe.in_flight);
        check(&mut probe, &live_roots);
        check(&mut probe, &live_roots);
        assert_eq!(Arc::strong_count(&probe.in_flight), before);
        assert_eq!(probe.next_generation, 3);
    }
}

use super::*;

#[tokio::test(start_paused = true)]
async fn daemon_edge_all_watch_replacements_wait_for_retirement() {
    let (control, pending, mut frames) = control(&["scope.watch"]);
    let scopes: HashMap<_, _> = (0..4096)
        .map(stamp)
        .map(|scope| (stamp_key(&scope), scope))
        .collect();
    let interval = Duration::from_secs(5);
    let mut watches = scope_watch::Watches::new(control.metrics.clone());
    watches.reconcile(&scopes, &control, interval);
    let mut shards = Vec::new();
    for _ in 0..16 {
        let open = request(&mut frames, "scope.watch").await;
        let selector: Value = serde_json::from_slice(&open.body).unwrap();
        let selectors: Vec<subc_client_rs::ScopeWatchSelector> =
            serde_json::from_value(selector["scopes"].clone()).unwrap();
        let key = scopes
            .keys()
            .find(|key| key.1 == selectors[0].scope_ref.scope_ref)
            .unwrap()
            .clone();
        shards.push(key);
        snapshot(&pending, &open);
    }
    for _ in 0..16 {
        let event = watches.receiver.recv().await.unwrap();
        watches.event(event, scopes.len());
    }
    let resume = watches.pause_retirement_for_test();
    assert!(watches.rebind(&shards[0], 2));
    assert!(watches.rebind(&shards[1], 2));
    watches.reconcile(&scopes, &control, interval);

    for churn in [false, true] {
        if churn {
            assert!(watches.rebind(&shards[0], 3));
            watches.reconcile(&scopes, &control, interval);
        }
        let early = tokio::time::timeout(
            Duration::from_millis(1),
            request(&mut frames, "scope.watch"),
        )
        .await;
        assert!(
            early.is_err(),
            "a replacement opened before retirement completed (churn={churn})"
        );
    }
    resume.send(()).unwrap();
    for _ in 0..2 {
        let open = request(&mut frames, "scope.watch").await;
        snapshot(&pending, &open);
    }
}

#[tokio::test(start_paused = true)]
async fn scope_watch_route_binds_and_live_reopens_make_zero_describes() {
    let (_dir, root) = test_support::test_root("scope-watch-bind-count");
    let (control, pending, mut frames) = control(&["scope.describe", "scope.watch"]);
    let scopes = Arc::new(StdMutex::new(
        (0..25)
            .map(|index| {
                let mut scope = stamp(index);
                scope.owner = Principal::Reserved {
                    module_id: "prefrontal".into(),
                };
                scope.owner_authorized = true;
                scope
            })
            .collect::<Vec<_>>(),
    ));
    let source = scopes.clone();
    let (handle, mut ended, worker) = start_with_scope_source(
        control.clone(),
        Arc::new(Executor::new()),
        Duration::from_secs(5),
        move || std::future::ready(source.lock().unwrap().clone()),
    );
    let watch = request(&mut frames, "scope.watch").await;
    assert_eq!(snapshot(&pending, &watch), 25);
    turns().await;
    assert!(
        frames.try_recv().is_err(),
        "25 live refs need zero initial describes"
    );
    for index in 25..28 {
        let mut scope = scopes.lock().unwrap()[0].clone();
        scope.scope_ref = format!("watched-{index}");
        scopes.lock().unwrap().push(scope.clone());
        let mut identity = test_support::route_identity(&root, "watch-session");
        Arc::get_mut(&mut identity.0).unwrap().scope = Some(scope);
        handle.routes(&HashMap::from([(route_key(index as u16, 1), identity)]));
        scope_watch::changed(scope_watch::Source::Shell);
        let replacement = request(&mut frames, "scope.watch").await;
        tokio::time::advance(Duration::from_secs(5)).await;
        turns().await;
        assert!(
            frames.try_recv().is_err(),
            "a bind's handoff must not start fallback describes"
        );
        assert_eq!(snapshot(&pending, &replacement), index + 1);
        turns().await;
        assert!(
            frames.try_recv().is_err(),
            "a live reopen must not describe the shard again"
        );
    }
    assert_eq!(
        control
            .metrics
            .scope_descriptions
            .lock()
            .unwrap()
            .scope_watch_health()["descriptions"],
        0
    );
    assert!(ended.try_recv().is_err());
    worker.abort();
    let _ = worker.await;
}

#[tokio::test(start_paused = true)]
async fn scope_watch_handoff_deadline_survives_churn_and_failure_drops_coverage() {
    for fail in [false, true] {
        let (control, pending, mut frames) = control(&["scope.describe", "scope.watch"]);
        let scope = stamp(0);
        let mut scopes = HashMap::from([(stamp_key(&scope), scope)]);
        let mut watches = scope_watch::Watches::new(control.metrics.clone());
        watches.reconcile(&scopes, &control, Duration::from_secs(5));
        let watch = request(&mut frames, "scope.watch").await;
        snapshot(&pending, &watch);
        let event = watches.receiver.recv().await.unwrap();
        assert!(watches.event(event, scopes.len()).is_empty());
        scopes.insert(stamp_key(&stamp(1)), stamp(1));
        watches.reconcile(&scopes, &control, Duration::from_secs(5));
        let _replacement = request(&mut frames, "scope.watch").await;
        assert!(watches.coverage(scopes.len()).all);
        let deadline = watches.next_retry().unwrap();
        tokio::time::advance(describe_timeout() / 2).await;
        scopes.insert(stamp_key(&stamp(2)), stamp(2));
        watches.reconcile(&scopes, &control, Duration::from_secs(5));
        let replacement = request(&mut frames, "scope.watch").await;
        assert_eq!(watches.next_retry(), Some(deadline));
        if fail {
            assert!(pending.resolve(
                Frame::build(
                    FrameType::StreamEnd,
                    control_flags(),
                    0,
                    0,
                    replacement.header.corr,
                    vec![]
                )
                .unwrap()
            ));
            let event = watches.receiver.recv().await.unwrap();
            watches.event(event, scopes.len());
        } else {
            tokio::time::advance(describe_timeout() / 2).await;
        }
        assert!(watches.coverage(scopes.len()).keys.is_empty());
        assert!(!watches.coverage(scopes.len()).all);
    }
}

#[tokio::test(start_paused = true)]
async fn scope_watch_end_during_handoff_is_confirmed_once_from_replacement_snapshot() {
    let (control, pending, mut frames) = control(&["scope.describe", "scope.watch"]);
    let scope = stamp(0);
    let scopes = Arc::new(StdMutex::new(vec![scope.clone()]));
    let source = scopes.clone();
    let (_handle, mut ended, worker) = start_with_scope_source(
        control,
        Arc::new(Executor::new()),
        Duration::from_secs(5),
        move || std::future::ready(source.lock().unwrap().clone()),
    );
    let watch = request(&mut frames, "scope.watch").await;
    snapshot(&pending, &watch);
    turns().await;
    scopes.lock().unwrap().push(stamp(1));
    scope_watch::changed(scope_watch::Source::Shell);
    let replacement = request(&mut frames, "scope.watch").await;
    tokio::time::advance(Duration::from_secs(5)).await;
    turns().await;
    assert!(frames.try_recv().is_err());
    let body: Value = serde_json::from_slice(&replacement.body).unwrap();
    let selectors: Vec<subc_client_rs::ScopeWatchSelector> =
        serde_json::from_value(body["scopes"].clone()).unwrap();
    response(
        &pending,
        &replacement,
        ScopeWatchResponse::new(
            selectors
                .into_iter()
                .map(|selector| ScopeWatchState {
                    status: if selector.scope_ref.scope_ref == scope.scope_ref {
                        ScopeWatchStatus::Ended
                    } else {
                        ScopeWatchStatus::Live
                    },
                    scope_ref: selector.scope_ref,
                    epoch: selector.epoch,
                    by_epoch: None,
                })
                .collect(),
        ),
    );
    let query = request(&mut frames, "scope.describe").await;
    let body: Value = serde_json::from_slice(&query.body).unwrap();
    assert_eq!(body["ref"], scope.scope_ref);
    assert!(ended.try_recv().is_err(), "a snapshot is not an end proof");
    response(
        &pending,
        &query,
        answer(&scope, subc_protocol::scope::ScopeStatus::Ended, 1),
    );
    assert_eq!(ended.recv().await.unwrap().stamp, scope);
    turns().await;
    assert!(ended.try_recv().is_err());
    while let Ok(frame) = frames.try_recv() {
        if frame.header.ty == FrameType::Cancel {
            continue;
        }
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(body["op"], "scope.watch", "a confirmed end acts once");
        snapshot(&pending, &frame);
    }
    worker.abort();
    let _ = worker.await;
}

/// Drives `Watches` like the scope worker does and answers as the daemon
/// would, counting what each opened watch costs.
struct Daemon {
    control: Arc<readiness::DaemonControl>,
    pending: readiness::PendingControlReplies,
    frames: mpsc::Receiver<WriterFrame>,
    watches: scope_watch::Watches,
    scopes: HashMap<scope_watch::Key, ScopeStamp>,
    open: HashMap<u64, Frame>,
    opens: usize,
    selectors: usize,
}
impl Daemon {
    fn new(scopes: impl IntoIterator<Item = usize>) -> Self {
        let (control, pending, frames) = control(&["scope.watch"]);
        Self {
            watches: scope_watch::Watches::new(control.metrics.clone()),
            control,
            pending,
            frames,
            scopes: scopes
                .into_iter()
                .map(|index| (stamp_key(&stamp(index)), stamp(index)))
                .collect(),
            open: HashMap::new(),
            opens: 0,
            selectors: 0,
        }
    }
    fn set(&mut self, index: usize, held: bool) {
        if held {
            self.scopes.insert(stamp_key(&stamp(index)), stamp(index));
        } else {
            self.scopes.remove(&stamp_key(&stamp(index)));
        }
    }
    fn reconcile(&mut self) {
        self.watches
            .reconcile(&self.scopes, &self.control, Duration::from_secs(60));
    }
    /// Take every queued frame. The daemon refuses a seventeenth watch, so a
    /// replacement must never arrive before the cancellation that makes room.
    async fn requests(&mut self) -> Vec<Frame> {
        turns().await;
        let mut opened = Vec::new();
        while let Ok(frame) = self.frames.try_recv() {
            let frame = frame.frame;
            if frame.header.ty == FrameType::Cancel {
                self.open.remove(&frame.header.corr);
                continue;
            }
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(body["op"], "scope.watch");
            self.opens += 1;
            self.selectors += body["scopes"].as_array().unwrap().len();
            self.open.insert(frame.header.corr, frame.clone());
            assert!(self.open.len() <= 16, "too many watches at once");
            opened.push(frame);
        }
        opened
    }
    async fn events(&mut self) -> Vec<scope_watch::Key> {
        turns().await;
        let mut observed = Vec::new();
        while let Ok(event) = self.watches.receiver.try_recv() {
            observed.extend(self.watches.event(event, self.scopes.len()));
        }
        observed
    }
    /// Apply a membership change and complete every watch it opened. Returns
    /// the scope references each new watch asked for.
    async fn settle(&mut self) -> Vec<HashSet<String>> {
        self.reconcile();
        let opened = self.requests().await;
        for watch in &opened {
            snapshot(&self.pending, watch);
        }
        assert!(self.events().await.is_empty());
        self.assert_covered();
        opened.iter().map(selected).collect()
    }
    /// Full coverage must be backed by open watches that name every held scope.
    fn assert_covered(&self) {
        let coverage = self.watches.coverage(self.scopes.len());
        assert!(coverage.all);
        assert_eq!(coverage.keys, self.scopes.keys().cloned().collect());
        let selected: HashSet<_> = self.open.values().flat_map(selected).collect();
        assert!(self.scopes.keys().all(|key| selected.contains(&key.1)));
    }
    fn watch_of(&self, index: usize) -> Frame {
        let reference = stamp(index).scope_ref;
        self.open
            .values()
            .find(|watch| selected(watch).contains(&reference))
            .unwrap()
            .clone()
    }
}
fn selected(watch: &Frame) -> HashSet<String> {
    let body: Value = serde_json::from_slice(&watch.body).unwrap();
    body["scopes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|selector| selector["scope_ref"]["ref"].as_str().unwrap().into())
        .collect()
}
fn refs(indexes: impl IntoIterator<Item = usize>) -> HashSet<String> {
    indexes
        .into_iter()
        .map(|index| stamp(index).scope_ref)
        .collect()
}

/// One busy hour: 83 scopes held throughout and 1,500 calls of about eleven
/// seconds from other scopes, which makes 3,000 membership changes. Reopening
/// everything for each change would name about 264,000 selectors. The first run
/// has thirty callers that keep returning and one new caller in twenty calls.
/// In the second, every call comes from a scope never seen before.
#[tokio::test(start_paused = true)]
async fn an_hour_of_scope_churn_opens_few_small_watches() {
    for (new_per_100, max_opens, max_selectors) in [(5, 800, 13_000), (100, 1_510, 28_000)] {
        let mut random = 0x9e37_79b9_u64;
        let mut next = |bound: u64| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random % bound
        };
        let mut daemon = Daemon::new(0..83);
        daemon.settle().await;
        (daemon.opens, daemon.selectors) = (0, 0);
        let mut starts: Vec<u64> = (0..1_500).map(|_| next(3_600_000)).collect();
        starts.sort_unstable();
        let mut ends = std::collections::BTreeSet::new();
        let (mut fresh, mut changes) = (10_000, 0);
        for at in starts {
            while let Some((end, caller)) = ends.first().copied() {
                if end > at {
                    break;
                }
                ends.pop_first();
                daemon.set(caller, false);
                daemon.settle().await;
                changes += 1;
            }
            let caller = if next(100) < new_per_100 {
                fresh += 1;
                fresh
            } else {
                loop {
                    let caller = 1_000 + next(30) as usize;
                    if !daemon.scopes.contains_key(&stamp_key(&stamp(caller))) {
                        break caller;
                    }
                }
            };
            ends.insert((at + 1_000 + next(20_000), caller));
            daemon.set(caller, true);
            daemon.settle().await;
            changes += 1;
        }
        eprintln!(
            "{new_per_100}% new callers: {changes} membership changes, {} opens, {} selectors",
            daemon.opens, daemon.selectors
        );
        assert!(changes > 2_900);
        assert!(daemon.opens <= max_opens, "{} opens", daemon.opens);
        assert!(
            daemon.selectors <= max_selectors,
            "{} selectors",
            daemon.selectors
        );
    }
}

#[tokio::test(start_paused = true)]
async fn opening_a_watch_names_each_selector_a_fixed_number_of_times() {
    let mut daemon = Daemon::new(0..256);
    let before = scope_watch::SELECTED_KEYS.with(std::cell::Cell::get);
    daemon.settle().await;
    assert_eq!((daemon.opens, daemon.selectors), (1, 256));
    // Once to group the selector's scopes, once for its snapshot state and once
    // to look that state up. Comparing each selector with each state instead
    // would take 256 steps per selector.
    let named = scope_watch::SELECTED_KEYS.with(std::cell::Cell::get) - before;
    assert_eq!(named, 3 * 256);
}

#[tokio::test(start_paused = true)]
async fn a_new_scope_beside_a_large_watch_opens_alone_and_keeps_the_handoff_rules() {
    let mut daemon = Daemon::new(0..60);
    assert_eq!(daemon.settle().await, [refs(0..60)]);
    daemon.set(60, true);
    daemon.reconcile();
    let opened = daemon.requests().await;
    assert_eq!(
        opened.iter().map(selected).collect::<Vec<_>>(),
        [refs([60])]
    );
    // The new scope waits for its first snapshot no longer than a scope that
    // joins an existing watch, and more changes do not extend the wait.
    assert!(daemon.watches.coverage(61).all);
    let deadline = daemon.watches.next_retry().unwrap();
    tokio::time::advance(describe_timeout() / 2).await;
    daemon.set(61, true);
    daemon.reconcile();
    let replacement = daemon.requests().await;
    assert_eq!(selected(&replacement[0]), refs([60, 61]));
    assert_eq!(daemon.watches.next_retry(), Some(deadline));
    tokio::time::advance(describe_timeout() / 2).await;
    let coverage = daemon.watches.coverage(62);
    assert!(
        !coverage.all,
        "an unanswered open must fall back to polling"
    );
    assert_eq!(coverage.keys.len(), 60);
}

#[tokio::test(start_paused = true)]
async fn a_scope_that_returns_unreported_is_covered_without_a_new_watch() {
    let mut daemon = Daemon::new(0..3);
    daemon.settle().await;
    daemon.set(2, false);
    assert!(daemon.settle().await.is_empty());
    assert!(!daemon
        .watches
        .healthy_keys()
        .contains(&stamp_key(&stamp(2))));
    daemon.set(2, true);
    assert!(daemon.settle().await.is_empty());
    // Another scope's arrival keeps following the one that is away.
    daemon.set(2, false);
    daemon.settle().await;
    daemon.set(3, true);
    assert_eq!(daemon.settle().await, [refs(0..4)]);
    daemon.set(2, true);
    assert!(daemon.settle().await.is_empty());
    // The last held scope's departure ends the stream itself.
    for index in 0..4 {
        daemon.set(index, false);
    }
    daemon.settle().await;
    assert!(daemon.open.is_empty());
    daemon.set(2, true);
    assert_eq!(daemon.settle().await, [refs([2])]);
}

/// A push is sent once. A scope that was reported, or doubted in any other
/// way, must not count as covered by the same stream when it returns.
#[tokio::test(start_paused = true)]
async fn a_scope_reported_or_doubted_before_it_returns_needs_a_new_watch() {
    let away = stamp(1);
    let key = stamp_key(&away);
    for case in [
        "ended while away",
        "ended before leaving",
        "doubted",
        "rebound",
    ] {
        let mut daemon = Daemon::new(0..2);
        daemon.settle().await;
        let watch = daemon.watch_of(1);
        if case == "ended before leaving" {
            push(&daemon.pending, &watch, &away, ScopeWatchEvent::Ended);
            assert_eq!(daemon.events().await, [key.clone()]);
        }
        daemon.set(1, false);
        assert!(daemon.settle().await.is_empty());
        match case {
            "ended while away" => {
                push(&daemon.pending, &watch, &away, ScopeWatchEvent::Ended);
                assert_eq!(daemon.events().await, [key.clone()]);
            }
            "doubted" => daemon.watches.distrust(&key),
            "rebound" => assert!(daemon.watches.rebind(&key, 2)),
            _ => {}
        }
        daemon.set(1, true);
        daemon.reconcile();
        let opened = daemon.requests().await;
        assert_eq!(opened.len(), 1, "{case}");
        assert_eq!(selected(&opened[0]), refs(0..2), "{case}");
        // Its first snapshot reports the end that the old stream already spent.
        snapshot_status(&daemon.pending, &opened[0], ScopeWatchStatus::Ended);
        assert!(daemon.events().await.contains(&key), "{case}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_failed_watch_forgets_the_scopes_that_left_it() {
    let mut daemon = Daemon::new(0..2);
    daemon.settle().await;
    daemon.set(1, false);
    daemon.settle().await;
    let watch = daemon.watch_of(0);
    assert!(daemon.pending.resolve(
        Frame::build(
            FrameType::StreamEnd,
            control_flags(),
            0,
            0,
            watch.header.corr,
            vec![]
        )
        .unwrap()
    ));
    assert!(daemon.events().await.is_empty());
    assert!(daemon.watches.coverage(1).keys.is_empty());
    daemon.set(1, true);
    assert_eq!(daemon.settle().await, [refs(0..2)]);
}

/// Fill all sixteen slots with small watches and keep adding scopes. Small
/// watches must join to make room, and no scope may lose its coverage.
#[tokio::test(start_paused = true)]
async fn full_watch_slots_join_small_watches_and_keep_every_scope_covered() {
    let mut daemon = Daemon::new([]);
    let mut merged = false;
    for batch in 0..60 {
        for index in batch * 32..(batch + 1) * 32 {
            daemon.set(index, true);
        }
        let before = daemon.open.len();
        let opened = daemon.settle().await;
        merged |= opened.iter().any(|watch| watch.len() > 32);
        assert!(opened.len() <= 2, "{} opens", opened.len());
        assert!(daemon.open.len() <= before + 1);
    }
    assert!(merged);
    assert_eq!(daemon.scopes.len(), 1_920);
}

/// The whole worker: an end pushed while a scope is away neither ends it nor
/// goes missing. It is confirmed by a describe after the scope returns.
#[tokio::test(start_paused = true)]
async fn an_end_pushed_while_a_scope_is_away_is_confirmed_after_it_returns() {
    let (control, pending, mut frames) = control(&["scope.describe", "scope.watch"]);
    let hints = Arc::new(TestHints::default());
    let scopes = Arc::new(StdMutex::new(vec![stamp(0), stamp(1)]));
    let source = scopes.clone();
    let (_handle, mut ended, worker) = start_with_scope_source_and_notifier(
        control,
        Arc::new(Executor::new()),
        Duration::from_secs(60),
        move || std::future::ready(source.lock().unwrap().clone()),
        Some(hints.clone()),
    );
    let change = |held: Vec<ScopeStamp>| {
        *scopes.lock().unwrap() = held;
        hints.changed(scope_watch::Source::Shell);
    };
    let watch = request(&mut frames, "scope.watch").await;
    assert_eq!(snapshot(&pending, &watch), 2);
    turns().await;
    change(vec![stamp(0)]);
    turns().await;
    tokio::time::advance(scope_watch::DEBOUNCE).await;
    turns().await;
    assert!(frames.try_recv().is_err(), "leaving opens nothing");
    push(&pending, &watch, &stamp(1), ScopeWatchEvent::Ended);
    turns().await;
    assert!(frames.try_recv().is_err(), "nothing is held to describe");
    assert!(ended.try_recv().is_err());

    change(vec![stamp(0), stamp(1)]);
    let replacement = request(&mut frames, "scope.watch").await;
    assert_eq!(selected(&replacement), refs(0..2));
    let body: Value = serde_json::from_slice(&replacement.body).unwrap();
    let selectors: Vec<subc_client_rs::ScopeWatchSelector> =
        serde_json::from_value(body["scopes"].clone()).unwrap();
    response(
        &pending,
        &replacement,
        ScopeWatchResponse::new(
            selectors
                .into_iter()
                .map(|selector| ScopeWatchState {
                    status: if selector.scope_ref.scope_ref == stamp(1).scope_ref {
                        ScopeWatchStatus::Ended
                    } else {
                        ScopeWatchStatus::Live
                    },
                    scope_ref: selector.scope_ref,
                    epoch: selector.epoch,
                    by_epoch: None,
                })
                .collect(),
        ),
    );
    let query = request(&mut frames, "scope.describe").await;
    assert!(ended.try_recv().is_err(), "a snapshot is not an end proof");
    response(
        &pending,
        &query,
        answer(&stamp(1), subc_protocol::scope::ScopeStatus::Ended, 1),
    );
    assert_eq!(ended.recv().await.unwrap().stamp, stamp(1));
    worker.abort();
    let _ = worker.await;
}

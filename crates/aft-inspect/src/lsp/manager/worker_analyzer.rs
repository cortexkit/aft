use super::*;
use crate::lsp::client::{rust_analyzer_capacity, RustAnalyzerPermit, WorkerAnalyzerAdmission};
use std::sync::atomic::{AtomicU8, Ordering};

const RECLAIM_IDLE_AGE: Duration = Duration::from_secs(2 * 60);
const CAPACITY_WAIT_LIMIT: Duration = Duration::from_secs(60);
// Exits notify waiters through the permit. Aging into eligibility, ending a
// check, and releasing a busy manager can also make a slot reclaimable.
const CAPACITY_RECHECK_INTERVAL: Duration = Duration::from_millis(50);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum RustAnalyzerSession {
    Head = 1,
    Worker = 2,
}

const HEAD_PROMOTION_PENDING: u8 = 3;

/// A root starts unclaimed (with Cargo enabled). A head claim is permanent for
/// this manager; workers can share the analyzer without changing its policy.
#[derive(Default)]
pub struct RustAnalyzerPolicy(AtomicU8);

impl RustAnalyzerPolicy {
    pub fn is_worker(&self) -> bool {
        self.0.load(Ordering::Acquire) == RustAnalyzerSession::Worker as u8
    }

    /// Record the head claim without taking the manager lock. Only the caller
    /// that changes worker policy to pending needs to queue the replacement.
    pub fn claim_head(&self) -> bool {
        match self.0.compare_exchange(
            0,
            RustAnalyzerSession::Head as u8,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Err(policy) if policy == RustAnalyzerSession::Worker as u8 => self
                .0
                .compare_exchange(
                    policy,
                    HEAD_PROMOTION_PENDING,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                )
                .is_ok(),
            _ => false,
        }
    }

    pub fn is_claimed(&self) -> bool {
        self.0.load(Ordering::Acquire) != 0
    }

    pub fn head_promotion_pending(&self) -> bool {
        self.0.load(Ordering::Acquire) == HEAD_PROMOTION_PENDING
    }
}

#[derive(Default)]
#[doc(hidden)]
pub struct DiagnosticsActivity {
    pub(super) active: usize,
    last_finished: Option<Instant>,
}

#[doc(hidden)]
pub struct DiagnosticsActivityGuard(Arc<parking_lot::Mutex<DiagnosticsActivity>>);

impl DiagnosticsActivityGuard {
    #[doc(hidden)]
    pub fn begin(activity: &Arc<parking_lot::Mutex<DiagnosticsActivity>>) -> Self {
        activity.lock().active += 1;
        Self(Arc::clone(activity))
    }

    pub(super) fn belongs_to(
        &self,
        activity: &Arc<parking_lot::Mutex<DiagnosticsActivity>>,
    ) -> bool {
        Arc::ptr_eq(&self.0, activity)
    }
}

impl Drop for DiagnosticsActivityGuard {
    fn drop(&mut self) {
        let mut activity = self.0.lock();
        activity.active -= 1;
        activity.last_finished = Some(Instant::now());
    }
}

fn reclaim_priority(
    left: &(Instant, ServerKey),
    right: &(Instant, ServerKey),
) -> std::cmp::Ordering {
    left.0
        .cmp(&right.0)
        .then_with(|| server_key_sort(&left.1, &right.1))
}

impl LspManager {
    pub fn note_rust_analyzer_session(&mut self, session: RustAnalyzerSession) {
        match session {
            RustAnalyzerSession::Head => {
                self.rust_worker_policy.claim_head();
                self.finish_rust_analyzer_promotion();
            }
            RustAnalyzerSession::Worker => {
                // A head can claim an unclaimed manager without taking its lock.
                if self
                    .rust_worker_policy
                    .0
                    .compare_exchange(0, session as u8, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
                {
                    self.replace_rust_analyzers(false);
                }
            }
        }
    }

    pub fn finish_rust_analyzer_promotion(&mut self) {
        if self.rust_worker_policy.head_promotion_pending() {
            self.replace_rust_analyzers(true);
            self.rust_worker_policy
                .0
                .store(RustAnalyzerSession::Head as u8, Ordering::Release);
        }
    }

    fn replace_rust_analyzers(&mut self, promote_to_head: bool) {
        let starting = promote_to_head
            .then(|| self.starting.keys())
            .into_iter()
            .flatten();
        let keys: HashSet<_> = self
            .clients
            .keys()
            .chain(starting)
            .filter(|key| key.kind == ServerKind::Rust)
            .cloned()
            .collect();
        let mut retired = Vec::new();
        for key in keys {
            // A worker startup may already have reserved a permit or sent
            // worker-only initialize options. Start fresh on a head claim.
            if promote_to_head {
                if let Some(reservation) = self.starting.remove(&key) {
                    if let Some(client) = reservation.signal.cancel_and_take_client() {
                        retired.push((key.clone(), client));
                    } else if reservation.signal.initialize_cancellation.is_none() {
                        self.child_registry.force_kill_server(&key.root, &key.kind);
                    }
                }
            }
            self.forget_server_state(Some(&key));
            self.pending_diagnostic_observations
                .retain(|observation| observation.server_key != key);
            if let Some(client) = self.clients.remove(&key) {
                client.fail_pending_requests();
                retired.push((key, client));
            }
        }
        self.wake_post_edit_waiters();
        self.inspect_rust_checks.clear();
        self.failed_spawns
            .retain(|key, _| key.kind != ServerKind::Rust);
        self.transient_backoff
            .retain(|key, _| key.kind != ServerKind::Rust);
        // Reap off-lock; inspect can wait for capacity if the old child still
        // owns the last slot needed by its replacement.
        Self::spawn_idle_lsp_reap(retired);
    }

    pub fn disable_rust_cargo_for_worker(&mut self) {
        self.note_rust_analyzer_session(RustAnalyzerSession::Worker);
    }

    #[doc(hidden)]
    pub fn rust_worker_policy(&self) -> Arc<RustAnalyzerPolicy> {
        self.rust_worker_policy.clone()
    }

    #[doc(hidden)]
    pub fn rust_cargo_disabled_for_worker(&self) -> bool {
        self.rust_worker_policy.is_worker()
    }

    #[doc(hidden)]
    pub fn diagnostics_activity(&self) -> Arc<parking_lot::Mutex<DiagnosticsActivity>> {
        Arc::clone(&self.diagnostics_activity)
    }

    #[doc(hidden)]
    pub fn enable_background_document_pulls(
        &mut self,
        owner: Weak<parking_lot::Mutex<LspManager>>,
    ) {
        self.startup_owner = owner.clone();
        self.capacity.lock().managers.push(owner.clone());
        self.background_pull_owner = owner;
    }

    #[doc(hidden)]
    pub fn set_server_capacity(&mut self, capacity: Arc<parking_lot::Mutex<ServerCapacity>>) {
        self.capacity = capacity;
    }

    pub(super) fn worker_analyzer_admission(&self, config: &Config) -> WorkerAnalyzerAdmission {
        WorkerAnalyzerAdmission {
            root: self.worker_analyzer_root.clone(),
            project_limit: config.lsp_worker_rust_analyzers,
            process_limit: config
                .lsp_user_worker_rust_analyzers
                .unwrap_or(config.lsp_worker_rust_analyzers),
        }
    }

    fn oldest_reclaimable_worker(
        &self,
        activity: &DiagnosticsActivity,
        now: Instant,
    ) -> Option<(Instant, ServerKey)> {
        if activity.active != 0 {
            return None;
        }
        self.clients
            .iter()
            .filter(|(key, client)| {
                key.kind == ServerKind::Rust
                    && !self.starting.contains_key(*key)
                    && client.can_reclaim_worker_analyzer()
            })
            .map(|(key, client)| {
                let last_used = client.last_used_at();
                (
                    last_used.max(activity.last_finished.unwrap_or(last_used)),
                    key.clone(),
                )
            })
            .filter(|(last_used, _)| now.saturating_duration_since(*last_used) >= RECLAIM_IDLE_AGE)
            .min_by(reclaim_priority)
    }
}

fn try_reclaim_worker(
    shared: &parking_lot::Mutex<ServerCapacity>,
    requester: &ServerKey,
    admission: &WorkerAnalyzerAdmission,
) {
    let Some(mut shared) = shared.try_lock() else {
        return;
    };
    // A detached client retains its process permit until it exits. Do not
    // stop a second analyzer merely because the first is still shutting down.
    let capacity = rust_analyzer_capacity();
    let Some(failure) = capacity.exhausted(admission) else {
        return;
    };
    if shared.worker_reap.strong_count() != 0 || failure.cap == 0 {
        return;
    }
    let now = Instant::now();
    let mut oldest = None;
    for owner in &shared.managers {
        let Some(owner) = owner.upgrade() else {
            continue;
        };
        // Ordinary startup can hold a manager while taking the shared lock.
        // Never wait for a manager while holding that lock in reverse order.
        let Some(manager) = owner.try_lock() else {
            continue;
        };
        if failure.project_limited && !admission.root.same_root(&manager.worker_analyzer_root) {
            continue;
        }
        let activity = manager.diagnostics_activity.lock();
        if let Some(candidate) = manager.oldest_reclaimable_worker(&activity, now) {
            if oldest
                .as_ref()
                .is_none_or(|(best, _)| reclaim_priority(&candidate, best).is_lt())
            {
                oldest = Some((candidate, Arc::clone(&owner)));
            }
        }
    }
    let Some((candidate, owner)) = oldest else {
        return;
    };
    let Some(mut manager) = owner.try_lock() else {
        return;
    };
    let activity = Arc::clone(&manager.diagnostics_activity);
    let activity = activity.lock();
    if manager.oldest_reclaimable_worker(&activity, now).as_ref() != Some(&candidate)
        || capacity.exhausted(admission).is_none_or(|failure| {
            failure.project_limited && !admission.root.same_root(&manager.worker_analyzer_root)
        })
    {
        return;
    }
    let (_, key) = candidate;
    let client = manager.detach_idle_client(&key);
    let lease = Arc::new(());
    shared.worker_reap = Arc::downgrade(&lease);
    drop(activity);
    drop(manager);
    drop(shared);
    slog_info!(
        "reclaimed idle worker rust-analyzer workspace={} for workspace={}",
        key.root.display(),
        requester.root.display()
    );
    LspManager::spawn_idle_lsp_reap_with_lease(vec![(key, client)], Some(lease));
}

fn reserve_worker_permit(
    shared: &parking_lot::Mutex<ServerCapacity>,
    server: &ServerKey,
    admission: &WorkerAnalyzerAdmission,
    signal: &StartSignal,
    startup_deadline: Instant,
) -> Result<RustAnalyzerPermit, LspError> {
    let capacity = rust_analyzer_capacity();
    let deadline = startup_deadline.min(Instant::now() + CAPACITY_WAIT_LIMIT);
    let cancellation = crate::executor::current_job_cancellation();
    loop {
        if signal.cancelled.load(std::sync::atomic::Ordering::Acquire)
            || cancellation
                .as_ref()
                .is_some_and(|token| token.cancel_requested_before_commit())
        {
            return Err(LspError::ProjectClosed);
        }
        let failure = match capacity.try_acquire(admission) {
            Ok(permit) => return Ok(permit),
            Err(failure) => failure,
        };
        if failure.cap == 0 || Instant::now() >= deadline {
            return Err(capacity.refuse(failure).into());
        }
        try_reclaim_worker(shared, server, admission);
        capacity.wait_for_release(
            admission,
            deadline
                .saturating_duration_since(Instant::now())
                .min(CAPACITY_RECHECK_INTERVAL),
        );
        if Instant::now() >= deadline {
            return Err(capacity.refuse(failure).into());
        }
    }
}

fn begin_inspect_start(
    manager: &Arc<parking_lot::Mutex<LspManager>>,
    candidate: &ApplicableServerCandidate,
    server: &ServerKey,
    config: &Config,
    deadline: Instant,
    inspect: Option<&InspectCapacity<'_>>,
    admitted: &mut impl FnMut(),
) -> (ServerAttemptResult, Option<Arc<StartSignal>>) {
    let (mut prepared, signal, capacity) = {
        let mut lsp = manager.lock();
        loop {
            lsp.startup_owner = Arc::downgrade(manager);
            let start = lsp.admit_file_server_start(
                &candidate.definition,
                server,
                &candidate.source_file,
                config,
                true,
                inspect.map(capacity::AdmissionRequest::Inspect),
            );
            let signal = lsp.starting.get(server).map(|r| Arc::clone(&r.signal));
            match start {
                FileServerStart::Retiring { result, releases } => {
                    drop(lsp);
                    if !releases.wait_for_release(deadline) || Instant::now() >= deadline {
                        return (result, None);
                    }
                    let Some(locked) = manager.try_lock_until(deadline) else {
                        return (result, None);
                    };
                    if Instant::now() >= deadline {
                        return (result, None);
                    }
                    lsp = locked;
                }
                FileServerStart::Spawn(prepared)
                    if server.kind == ServerKind::Rust && lsp.rust_cargo_disabled_for_worker() =>
                {
                    admitted();
                    break (
                        prepared,
                        signal.expect("a prepared startup has a reservation"),
                        Arc::clone(&lsp.capacity),
                    );
                }
                start => {
                    let result = lsp.launch_file_server_start(server, start);
                    admitted();
                    return (result, signal);
                }
            }
        }
    };

    // Reserve before starting the child, but outside the manager lock so other
    // clients can finish their work or shut down while inspect waits.
    match reserve_worker_permit(
        &capacity,
        server,
        &prepared.worker_admission,
        &signal,
        deadline,
    ) {
        Ok(permit) => {
            prepared.worker_permit = Some(permit);
            let lsp = manager.lock();
            if lsp
                .starting
                .get(server)
                .is_some_and(|r| Arc::ptr_eq(&r.signal, &signal))
            {
                lsp.launch_file_server_start(server, FileServerStart::Spawn(prepared));
            }
        }
        Err(error) => {
            let exit_log_line = match &error {
                LspError::Io(io) => format!(
                    "exited {:?} {} (spawn failed): pid=none phase={} status=never started elapsed=0.0s error={:?}",
                    server.kind, server.root.display(), ServerPhase::Spawn, io.to_string()
                ),
                _ => String::new(),
            };
            signal.complete(Err(SpawnFailure::NotStarted {
                error,
                exit_log_line,
            }));
        }
    }
    (
        ServerAttemptResult::InProgress {
            server_key: server.clone(),
        },
        Some(signal),
    )
}

/// Start or join one producer's reserved startup without holding the manager
/// mutex across process creation, initialization, or waiting for completion.
/// The request deadline limits waiting, not the worker's initialize handshake.
pub fn start_applicable_server_unlocked(
    manager: &Arc<parking_lot::Mutex<LspManager>>,
    snapshot: &ApplicableServerSnapshot,
    server: &ServerKey,
    config: &Config,
    deadline: Instant,
) -> ApplicableServerStartOutcomes {
    start_inspect_server_ordered(manager, snapshot, server, config, deadline, None, || {})
}

/// Signal the next admission after this producer has reserved or reused its
/// slot (or been refused), without making it wait for the initialize handshake.
pub fn start_inspect_server_ordered(
    manager: &Arc<parking_lot::Mutex<LspManager>>,
    snapshot: &ApplicableServerSnapshot,
    server: &ServerKey,
    config: &Config,
    deadline: Instant,
    inspect: Option<&InspectCapacity<'_>>,
    admitted: impl FnOnce(),
) -> ApplicableServerStartOutcomes {
    let mut admitted = Some(admitted);
    let mut outcomes = ApplicableServerStartOutcomes {
        failures: snapshot
            .producer_failures
            .iter()
            .filter(|f| f.server_key == *server)
            .cloned()
            .collect(),
        ..ApplicableServerStartOutcomes::default()
    };
    let Some(candidate) = snapshot.candidates.iter().find(|c| c.key == *server) else {
        return outcomes;
    };
    let mut retried_abandoned = false;
    let result = loop {
        if Instant::now() >= deadline {
            outcomes.deadline_exceeded = Some(server.clone());
            return outcomes;
        }
        let (initial, signal) = begin_inspect_start(
            manager,
            candidate,
            server,
            config,
            deadline,
            inspect,
            &mut || {
                if let Some(admitted) = admitted.take() {
                    admitted();
                }
            },
        );
        let abandoned_before_join = signal.as_ref().is_some_and(|signal| {
            signal
                .request_deadline_exceeded
                .load(std::sync::atomic::Ordering::Acquire)
        });
        let result = if let (ServerAttemptResult::InProgress { .. }, Some(signal)) =
            (&initial, signal)
        {
            wait_for_startup_outcome(|| manager.lock(), &signal, deadline).unwrap_or_else(|| {
                signal
                    .request_deadline_exceeded
                    .store(true, std::sync::atomic::Ordering::Release);
                initial
            })
        } else {
            initial
        };
        // A new request can overlap cleanup of an earlier timed-out request.
        // Observe its result, then retry once with the new request's budget and
        // configuration instead of returning that abandoned attempt's failure.
        if abandoned_before_join
            && !retried_abandoned
            && matches!(
                result,
                ServerAttemptResult::SpawnFailed { .. }
                    | ServerAttemptResult::BinaryNotInstalled { .. }
            )
            && Instant::now() < deadline
        {
            let lsp = manager.lock();
            if !lsp.is_quiesced() && lsp.failure_to_replay(server).is_none() {
                retried_abandoned = true;
                continue;
            }
        }
        break result;
    };
    match result {
        ServerAttemptResult::Ok { server_key } => outcomes.successful.push(server_key),
        ServerAttemptResult::InProgress { server_key } => {
            outcomes.in_progress.push(server_key.clone());
            outcomes.deadline_exceeded = Some(server_key);
        }
        result => outcomes.failures.push(ApplicableServerFailure {
            server_key: server.clone(),
            result,
        }),
    }
    outcomes
}

#[cfg(test)]
mod tests {
    use super::*;

    static WORKER_CAPACITY_TEST_LOCK: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

    fn analyzer(
        root: PathBuf,
        shared: &Arc<parking_lot::Mutex<ServerCapacity>>,
        worker: bool,
    ) -> (Arc<parking_lot::Mutex<LspManager>>, ServerKey) {
        std::fs::create_dir(&root).unwrap();
        let key = ServerKey {
            kind: ServerKind::Rust,
            root,
        };
        let manager = Arc::new(parking_lot::Mutex::new(LspManager::new()));
        let mut locked = manager.lock();
        locked.set_server_capacity(Arc::clone(shared));
        locked.enable_background_document_pulls(Arc::downgrade(&manager));
        let binary = crate::fake_lsp_test_helper::fake_server_binary();
        locked.override_binary(ServerKind::Rust, binary.clone());
        if worker {
            locked.disable_rust_cargo_for_worker();
        }
        let (events, _receiver) = crossbeam_channel::unbounded();
        let mut client = LspClient::spawn_with_reclaim_root(
            ServerKind::Rust,
            key.root.clone(),
            &binary,
            &[],
            &HashMap::from([("AFT_FAKE_LSP_HOLD_HOVER".into(), "1".into())]),
            LspEventSender::Standalone(events),
            locked.child_registry.clone(),
            None,
            worker,
        )
        .expect("spawn fake rust-analyzer");
        client.initialize(&key.root, None).unwrap();
        locked.clients.insert(key.clone(), client);
        drop(locked);
        (manager, key)
    }

    fn aged(manager: &parking_lot::Mutex<LspManager>, key: &ServerKey, at: Instant) {
        manager
            .lock()
            .clients
            .get_mut(key)
            .unwrap()
            .set_last_used_at_for_test(at);
    }

    #[test]
    fn shared_rust_analyzer_policy_releases_worker_slot_and_reuses_head() {
        let _capacity_test = WORKER_CAPACITY_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(tmp.path());
        let file = root.join("lib.rs");
        std::fs::write(&file, "pub fn answer() -> u8 { 42 }\n").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'shared'\nversion = '0.1.0'\n[lib]\npath = 'lib.rs'\n",
        )
        .unwrap();
        let config = Config {
            lsp_worker_rust_analyzers: 1,
            lsp_user_worker_rust_analyzers: Some(usize::MAX),
            ..Config::default()
        };
        let mut manager = LspManager::new();
        manager.override_binary(
            ServerKind::Rust,
            crate::fake_lsp_test_helper::fake_server_binary(),
        );
        manager.note_rust_analyzer_session(RustAnalyzerSession::Worker);
        let admission = manager.worker_analyzer_admission(&config);
        let manager = Arc::new(parking_lot::Mutex::new(manager));
        let key = ServerKey {
            kind: ServerKind::Rust,
            root: root.clone(),
        };
        let start = || {
            let walk =
                walk_applicable_area(&root, Some(std::slice::from_ref(&file)), &config, None)
                    .unwrap();
            let snapshot = manager.lock().classify_applicable_servers(walk, &config);
            let outcome = start_applicable_server_unlocked(
                &manager,
                &snapshot,
                &key,
                &config,
                Instant::now() + Duration::from_secs(15),
            );
            assert_eq!(outcome.successful.as_slice(), std::slice::from_ref(&key));
            manager.lock().clients[&key].instance
        };

        let worker = start();
        let capacity = rust_analyzer_capacity();
        assert!(capacity.exhausted(&admission).is_some());

        manager
            .lock()
            .note_rust_analyzer_session(RustAnalyzerSession::Head);
        let head = start();
        assert_ne!(worker, head, "the worker initialized with Cargo disabled");
        capacity.wait_for_release(&admission, Duration::from_secs(5));
        assert!(capacity.exhausted(&admission).is_none());

        manager
            .lock()
            .note_rust_analyzer_session(RustAnalyzerSession::Worker);
        assert_eq!(
            start(),
            head,
            "the next worker must reuse the head analyzer"
        );
        assert!(!manager.lock().clients[&key].rust_cargo_disabled_for_worker);
    }

    #[test]
    fn shared_rust_analyzer_policy_reports_capacity_gap_when_retirement_outlasts_budget() {
        let _capacity_test = WORKER_CAPACITY_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(tmp.path());
        let file = root.join("lib.rs");
        std::fs::write(&file, "pub fn answer() -> u8 { 42 }\n").unwrap();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]\nname = 'shared'\nversion = '0.1.0'\n[lib]\npath = 'lib.rs'\n",
        )
        .unwrap();
        let config = Config {
            lsp_max_servers: 2,
            lsp_user_max_servers: Some(1),
            lsp_user_worker_rust_analyzers: Some(usize::MAX),
            ..Config::default()
        };
        let mut manager = LspManager::new();
        manager.override_binary(
            ServerKind::Rust,
            crate::fake_lsp_test_helper::fake_server_binary(),
        );
        manager.set_extra_env("AFT_FAKE_LSP_EXIT_DELAY_MS", "2500");
        manager.note_rust_analyzer_session(RustAnalyzerSession::Worker);
        let manager = Arc::new(parking_lot::Mutex::new(manager));
        let walk =
            walk_applicable_area(&root, Some(std::slice::from_ref(&file)), &config, None).unwrap();
        let snapshot = manager.lock().classify_applicable_servers(walk, &config);
        let key = &snapshot.server_keys[0];
        let start = |deadline| {
            start_applicable_server_unlocked(&manager, &snapshot, key, &config, deadline)
        };
        let worker = start(Instant::now() + Duration::from_secs(15));
        assert_eq!(worker.successful.as_slice(), std::slice::from_ref(key));

        assert!(manager.lock().rust_worker_policy.claim_head());
        let deadline = Instant::now() + Duration::from_millis(150);
        let head = start(deadline);
        assert!(
            Instant::now() >= deadline,
            "returned before waiting for capacity"
        );
        assert!(head.successful.is_empty());
        let [failure] = head.failures.as_slice() else {
            panic!(
                "expected one Rust analyzer capacity gap: {:?}",
                head.failures
            );
        };
        assert_eq!(&failure.server_key, key);
        assert!(failure
            .result
            .failure_reason()
            .ends_with("All language-server slots are busy."));
        assert_eq!(manager.lock().server_count(), 0);
    }

    #[test]
    fn rust_worker_inspect_capacity_reclaims_only_idle_lru_and_preserves_busy_workers() {
        let _capacity_test = WORKER_CAPACITY_TEST_LOCK.lock();
        let tmp = tempfile::tempdir().unwrap();
        let root = crate::path_identity::canonicalize_normalized(tmp.path());
        let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
        let (first, first_key) = analyzer(root.join("first-worker"), &shared, true);
        let (second, second_key) = analyzer(root.join("second-worker"), &shared, true);
        let (head, head_key) = analyzer(root.join("head"), &shared, false);
        let request_key = ServerKey {
            kind: ServerKind::Rust,
            root: root.join("request"),
        };
        let hover = first.lock().clients.get_mut(&first_key).unwrap().start_request::<lsp_types::request::HoverRequest>(
            serde_json::from_value(serde_json::json!({
                "textDocument": {
                    "uri": url::Url::from_file_path(first_key.root.join("lib.rs")).unwrap().as_str(),
                },
                "position": { "line": 0, "character": 0 },
            })).unwrap(),
        ).unwrap();
        second
            .lock()
            .clients
            .get_mut(&second_key)
            .unwrap()
            .record_rust_progress(
                "rust-analyzer/flycheck/0",
                "begin",
                Some("cargo check"),
                None,
            );
        let now = Instant::now();
        aged(
            &first,
            &first_key,
            now - RECLAIM_IDLE_AGE - Duration::from_secs(10),
        );
        aged(
            &second,
            &second_key,
            now - RECLAIM_IDLE_AGE - Duration::from_secs(5),
        );
        aged(
            &head,
            &head_key,
            now - RECLAIM_IDLE_AGE - Duration::from_secs(20),
        );

        let signal = StartSignal::default();
        let config = Config::default();
        let admission = LspManager::new().worker_analyzer_admission(&config);
        let deadline = Instant::now() + Duration::from_millis(120);
        let result = reserve_worker_permit(&shared, &request_key, &admission, &signal, deadline);
        assert!(
            Instant::now() >= deadline,
            "busy analyzers must not cause immediate refusal"
        );
        assert!(
            matches!(result, Err(LspError::Io(error)) if error.to_string().contains("rust_analyzer_capacity_exhausted"))
        );
        assert!(
            first.lock().clients.contains_key(&first_key),
            "pending request protects its analyzer"
        );
        assert!(
            second.lock().clients.contains_key(&second_key),
            "flycheck protects its analyzer"
        );

        assert!(hover.wait(Duration::ZERO).is_err());
        {
            let mut second = second.lock();
            let client = second.clients.get_mut(&second_key).unwrap();
            client.record_rust_progress("rust-analyzer/flycheck/0", "end", None, None);
            client.complete_rust_check_barrier_for_test();
        }

        let activity = Arc::clone(&first.lock().diagnostics_activity);
        let guard = DiagnosticsActivityGuard::begin(&activity);
        assert!(first
            .lock()
            .oldest_reclaimable_worker(&activity.lock(), Instant::now())
            .is_none());
        drop(guard);
        let last_finished = activity.lock().last_finished.unwrap();
        assert!(first
            .lock()
            .oldest_reclaimable_worker(
                &activity.lock(),
                last_finished + RECLAIM_IDLE_AGE - Duration::from_millis(1)
            )
            .is_none());
        assert!(first
            .lock()
            .oldest_reclaimable_worker(&activity.lock(), last_finished + RECLAIM_IDLE_AGE)
            .is_some());
        activity.lock().last_finished = Some(now - RECLAIM_IDLE_AGE - Duration::from_secs(10));

        let permit = reserve_worker_permit(
            &shared,
            &request_key,
            &admission,
            &signal,
            Instant::now() + Duration::from_secs(15),
        )
        .expect("the oldest idle worker should release a slot");
        assert!(
            !first.lock().clients.contains_key(&first_key),
            "oldest idle worker should be detached"
        );
        assert!(
            second.lock().clients.contains_key(&second_key),
            "only one worker should be reaped"
        );
        assert!(
            head.lock().clients.contains_key(&head_key),
            "head is never a reclaim candidate"
        );
        assert!(
            rust_analyzer_capacity().exhausted(&admission).is_some(),
            "new permit still counts toward the cap"
        );
        drop(permit);

        let file = first_key.root.join("lib.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        std::fs::write(
            first_key.root.join("Cargo.toml"),
            "[package]\nname = 'first-worker'\nversion = '0.1.0'\n[lib]\npath = 'lib.rs'\n",
        )
        .unwrap();
        let walk = walk_applicable_area(&first_key.root, Some(&[file]), &config, None).unwrap();
        let snapshot = first.lock().classify_applicable_servers(walk, &config);
        let outcome = start_applicable_server_unlocked(
            &first,
            &snapshot,
            &first_key,
            &config,
            Instant::now() + Duration::from_secs(15),
        );
        assert_eq!(
            outcome.successful,
            vec![first_key],
            "reclaimed worker restarts on its next inspect"
        );
    }
}

use super::*;
use std::sync::atomic::Ordering;

const CAPACITY_WARN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(super) struct RetiringCapacity(Vec<crossbeam_channel::Receiver<()>>);

impl RetiringCapacity {
    pub(super) fn wait_for_release(&self, deadline: Instant) -> bool {
        // An empty set means a slot was released while admission was checking.
        if self.0.is_empty() {
            return true;
        }
        let mut select = crossbeam_channel::Select::new();
        for release in &self.0 {
            select.recv(release);
        }
        let Ok(released) = select.select_deadline(deadline) else {
            return false;
        };
        let index = released.index();
        let _ = released.recv(&self.0[index]);
        true
    }
}

#[derive(Debug)]
pub(in crate::lsp) struct ServerCapacitySlot {
    key: ServerKey,
    retiring: AtomicBool,
    release: std::sync::OnceLock<(
        crossbeam_channel::Sender<()>,
        crossbeam_channel::Receiver<()>,
    )>,
}

impl ServerCapacitySlot {
    fn release_event(&self) -> crossbeam_channel::Receiver<()> {
        // The last slot owner disconnects the channel. Every waiter wakes
        // without keeping the retiring child in the capacity count itself.
        self.release
            .get_or_init(|| crossbeam_channel::bounded(0))
            .1
            .clone()
    }
}

struct CapacityRefusal {
    failure: StartFailure,
    retiring: Option<RetiringCapacity>,
}

/// A requesting inspect may reclaim a language server once it has collected
/// its diagnostics, or if it doesn't need that server in the current pass.
pub struct InspectCapacity<'a> {
    pub files: &'a HashMap<ServerKey, usize>,
    pub protected: &'a HashSet<ServerKey>,
}

#[derive(Clone, Copy)]
pub(super) enum AdmissionRequest<'a> {
    Inspect(&'a InspectCapacity<'a>),
    FileDiagnostics {
        activity: &'a DiagnosticsActivityGuard,
        protected: &'a HashSet<ServerKey>,
    },
}

impl ServerCapacity {
    fn should_warn(&mut self, key: &ServerKey, now: Instant) -> bool {
        let recent = |at| now.saturating_duration_since(at) < CAPACITY_WARN_INTERVAL;
        if self.last_warning.get(key).copied().is_some_and(recent) {
            return false;
        }
        // Expire old keys so closed worker roots do not accumulate in the daemon.
        self.last_warning.retain(|_, at| recent(*at));
        self.last_warning.insert(key.clone(), now);
        true
    }
}

fn warn_at_capacity(key: &ServerKey, limit: usize, local_full: bool, mut holders: Vec<ServerKey>) {
    holders.sort_unstable_by(server_key_sort);
    let holders = holders
        .iter()
        .map(|holder| {
            let root = holder.root.file_name().unwrap_or(holder.root.as_os_str());
            format!("{}:{}", holder.kind.id_str(), root.to_string_lossy())
        })
        .collect::<Vec<_>>()
        .join(", ");
    let scope = if local_full { "project" } else { "process" };
    tracing::warn!(
        reason = scope, limit_count = limit, server = key.kind.id_str(), path = %key.root.display(),
        slot_holders = %holders,
        "language server limit reached; startup was deferred"
    );
}

impl LspManager {
    /// Refuse a start on any thread where no caller was named. The daemon asks
    /// for this, because it serves callers with different rights: a forgotten
    /// thread must not start a server with more rights than its caller has.
    #[doc(hidden)]
    pub fn require_named_callers(&mut self) {
        self.callers_named = true;
    }

    /// The caller that this start is for, or why there is none.
    fn server_caller(&self) -> Result<ServerStart, &'static str> {
        match crate::lsp::server_start::current() {
            Some(ServerStart::Refused) => Err(crate::lsp::server_start::NOT_FOR_THIS_CALLER_REASON),
            Some(caller) => Ok(caller),
            None if self.callers_named => {
                tracing::warn!(
                    reason = "unknown_caller",
                    "a language server start came from a thread without a named caller"
                );
                Err(crate::lsp::server_start::UNKNOWN_CALLER_REASON)
            }
            None => Ok(ServerStart::Person),
        }
    }

    pub(super) fn begin_file_server_start(
        &mut self,
        def: &ServerDef,
        key: &ServerKey,
        file_path: &Path,
        config: &Config,
    ) -> FileServerStart {
        self.admit_file_server_start(def, key, file_path, config, false, None)
    }

    /// Reuse a running server, replay a failure, or reserve a startup under
    /// the manager lock before the caller starts the process off-lock.
    pub(super) fn admit_file_server_start(
        &mut self,
        def: &ServerDef,
        key: &ServerKey,
        file_path: &Path,
        config: &Config,
        wait_for_retiring: bool,
        request: Option<AdmissionRequest<'_>>,
    ) -> FileServerStart {
        self.finish_rust_analyzer_promotion();
        self.publish_completed_starts();
        if self.is_quiesced() {
            return FileServerStart::Failed(ServerAttemptResult::ProjectClosed);
        }
        let caller = match self.server_caller() {
            Ok(caller) => caller,
            // Not remembered: another caller's request may start the server.
            Err(reason) => {
                return FileServerStart::Failed(ServerAttemptResult::NotStarted {
                    reason: reason.into(),
                });
            }
        };
        if self.starting.contains_key(key) {
            return FileServerStart::Wait;
        }
        if self.clients.contains_key(key) {
            return FileServerStart::Running;
        }
        let installer = self.installer.snapshot();
        self.refresh_installer_state(&installer);
        if let Some(cached) = self.failure_to_replay_at(key, &installer) {
            return FileServerStart::Failed(cached);
        }
        let slot = match self.reserve_server_capacity(
            key,
            config.lsp_max_servers,
            config
                .lsp_user_max_servers
                .unwrap_or(config.lsp_max_servers),
            wait_for_retiring,
            request,
        ) {
            Ok(slot) => slot,
            Err(refusal) => {
                let result = self.record_file_start_failure(def, key, refusal.failure);
                return match refusal.retiring {
                    Some(releases) => FileServerStart::Retiring { result, releases },
                    None => FileServerStart::Failed(result),
                };
            }
        };
        self.capacity_slots.insert(key.clone(), slot);
        self.reap_unreferenced_children_for(key);
        self.log_transient_retry(key);
        let confined = matches!(caller, ServerStart::Confined(_));
        match self
            .prepare_spawn_with_installer(def, &key.root, file_path, config, &installer, caller)
        {
            Ok(mut prepared) => {
                prepared.capacity_slot = Some(Arc::downgrade(&self.capacity_slots[key]));
                self.starting.insert(
                    key.clone(),
                    StartReservation {
                        definition: Some(def.clone()),
                        source_file: Some(file_path.to_path_buf()),
                        instance: prepared.instance,
                        deferred_events: Vec::new(),
                        clients_generation: self.clients_generation,
                        folders_epoch: installer.folders_epoch,
                        signal: Arc::new(StartSignal::new(def.teardown)),
                        notification_versions: HashMap::new(),
                        pending_notifications: HashMap::new(),
                        removed_during_replay: HashSet::new(),
                        replay_pid: None,
                        confined,
                    },
                );
                FileServerStart::Spawn(Box::new(prepared))
            }
            Err(error) => {
                self.capacity_slots.remove(key);
                let result = self.record_file_start_failure(def, key, prepare_failure(error));
                self.note_confined_failure(key, confined);
                FileServerStart::Failed(result)
            }
        }
    }

    fn idle_client_for_admission(
        &self,
        request: Option<AdmissionRequest<'_>>,
        same_manager: bool,
        active: usize,
    ) -> Option<(usize, Instant, ServerKey)> {
        // Exclude only the requesting diagnostic activity in this manager.
        // A different request can still need its server between LSP requests.
        let owns_activity = same_manager
            && request.is_some_and(|request| match request {
                AdmissionRequest::Inspect(_) => true,
                AdmissionRequest::FileDiagnostics { activity, .. } => {
                    activity.belongs_to(&self.diagnostics_activity)
                }
            });
        if active > usize::from(owns_activity) {
            return None;
        }
        let protected = same_manager
            .then(|| match request {
                Some(AdmissionRequest::Inspect(pass)) => Some(pass.protected),
                Some(AdmissionRequest::FileDiagnostics { protected, .. }) => Some(protected),
                None => None,
            })
            .flatten();
        let files = match request {
            Some(AdmissionRequest::Inspect(pass)) => Some(pass.files),
            _ => None,
        };
        self.clients
            .iter()
            .filter(|(key, client)| {
                !self.starting.contains_key(*key)
                    && !client.has_pending_requests()
                    && protected.is_none_or(|keys| !keys.contains(*key))
            })
            .map(|(key, client)| {
                let files = files.and_then(|files| files.get(key)).copied().unwrap_or(0);
                (files, client.last_used_at(), key.clone())
            })
            .min_by(retirement_order)
    }

    fn capacity_failure(inspect_waits: bool) -> StartFailure {
        StartFailure {
            error: LspError::ServerNotReady(if inspect_waits {
                "All language-server slots are busy.".into()
            } else {
                "All language-server slots are busy. Retry later or narrow the request.".into()
            }),
            durability: FailureDurability::Capacity,
        }
    }

    #[cfg(test)]
    pub(super) fn make_server_capacity(
        &mut self,
        key: &ServerKey,
        max_servers: usize,
        process_limit: usize,
    ) -> Result<Arc<ServerCapacitySlot>, StartFailure> {
        self.reserve_server_capacity(key, max_servers, process_limit, false, None)
            .map_err(|refusal| refusal.failure)
    }

    /// Reserve a slot under the manager lock before spawning. The shared lock
    /// serializes admission across roots. At capacity, start one idle shutdown
    /// if possible and return a transient refusal until a child exits.
    fn reserve_server_capacity(
        &mut self,
        key: &ServerKey,
        max_servers: usize,
        process_limit: usize,
        wait_for_retiring: bool,
        request: Option<AdmissionRequest<'_>>,
    ) -> Result<Arc<ServerCapacitySlot>, CapacityRefusal> {
        // A project's stricter budget applies only to that root, not its peers.
        self.retiring_capacity_slots
            .retain(|slot| slot.strong_count() > 0);
        let shared = Arc::clone(&self.capacity);
        let mut capacity = shared.lock();
        // Record retirements while counting slots. A child can exit before the
        // eviction decision; the full count may already include its freed slot.
        let mut retirement_pending = !self.retiring_capacity_slots.is_empty();
        capacity.slots.retain(|slot| {
            let Some(slot) = slot.upgrade() else {
                return false;
            };
            retirement_pending |= slot.retiring.load(Ordering::Acquire);
            true
        });
        capacity
            .managers
            .retain(|manager| manager.strong_count() > 0);
        let local_live = self.server_count();
        let local_full = local_live + self.retiring_capacity_slots.len() >= max_servers;
        let shared_full = capacity.slots.len() >= process_limit;
        if local_full || shared_full {
            let limit = if local_full {
                max_servers
            } else {
                process_limit
            };
            let holders = capacity
                .should_warn(key, self.retry_clock.now())
                .then(|| self.capacity_holders(&capacity, local_full));
            let mut retiring = wait_for_retiring
                .then(|| {
                    self.retiring_capacity(
                        &capacity,
                        max_servers,
                        process_limit,
                        local_full,
                        shared_full,
                    )
                })
                .flatten();
            if retiring.is_none() {
                if !retirement_pending {
                    self.retire_client_for_admission(&capacity, local_full, request);
                }
                if wait_for_retiring {
                    retiring = self.retiring_capacity(
                        &capacity,
                        max_servers,
                        process_limit,
                        local_full,
                        shared_full,
                    );
                }
            }
            drop(capacity);
            if let Some(holders) = holders {
                warn_at_capacity(key, limit, local_full, holders);
            }
            return Err(CapacityRefusal {
                failure: Self::capacity_failure(wait_for_retiring),
                retiring,
            });
        }
        let slot = Arc::new(ServerCapacitySlot {
            key: key.clone(),
            retiring: AtomicBool::new(false),
            release: std::sync::OnceLock::new(),
        });
        capacity.slots.push(Arc::downgrade(&slot));
        Ok(slot)
    }

    fn retiring_capacity(
        &self,
        capacity: &ServerCapacity,
        max_servers: usize,
        process_limit: usize,
        local_full: bool,
        shared_full: bool,
    ) -> Option<RetiringCapacity> {
        let mut releases = Vec::new();
        if local_full && self.server_count() >= max_servers {
            return None;
        }
        if shared_full {
            let mut shared_live = 0;
            for slot in capacity.slots.iter().filter_map(Weak::upgrade) {
                if slot.retiring.load(Ordering::Acquire) {
                    if !local_full {
                        releases.push(slot.release_event());
                    }
                } else {
                    shared_live += 1;
                }
            }
            if shared_live >= process_limit {
                return None;
            }
            if !local_full && shared_live + releases.len() < capacity.slots.len() {
                releases.clear();
            }
        }
        // A release in another project cannot unblock a full local budget.
        if local_full {
            releases.extend(
                self.retiring_capacity_slots
                    .iter()
                    .filter_map(Weak::upgrade)
                    .map(|slot| slot.release_event()),
            );
            if releases.len() < self.retiring_capacity_slots.len() {
                releases.clear();
            }
        }
        Some(RetiringCapacity(releases))
    }

    fn capacity_holders(&self, capacity: &ServerCapacity, local_full: bool) -> Vec<ServerKey> {
        let live_slots =
            |slot: &Weak<ServerCapacitySlot>| slot.upgrade().map(|slot| slot.key.clone());
        if local_full {
            self.capacity_slots
                .keys()
                .cloned()
                .chain(self.retiring_capacity_slots.iter().filter_map(live_slots))
                .collect()
        } else {
            capacity.slots.iter().filter_map(live_slots).collect()
        }
    }

    fn retire_client_for_admission(
        &mut self,
        capacity: &ServerCapacity,
        local_full: bool,
        request: Option<AdmissionRequest<'_>>,
    ) {
        // A server can start shutting down after the capacity count.
        if capacity.slots.iter().any(|slot| {
            slot.upgrade()
                .is_some_and(|slot| slot.retiring.load(Ordering::Acquire))
        }) {
            return;
        }
        let activity = Arc::clone(&self.diagnostics_activity);
        let active = activity.lock();
        let mut oldest = self
            .idle_client_for_admission(request, true, active.active)
            .map(|candidate| (candidate, None));
        if !local_full {
            // Never wait for another root while holding this root's lock. Two
            // concurrent starts may refuse capacity, but cannot deadlock.
            for owner in &capacity.managers {
                let Some(owner) = owner.upgrade() else {
                    continue;
                };
                let Some(manager) = owner.try_lock() else {
                    continue;
                };
                let active = manager.diagnostics_activity.lock().active;
                if let Some(candidate) = manager.idle_client_for_admission(request, false, active) {
                    let earlier = oldest
                        .as_ref()
                        .is_none_or(|(best, _)| retirement_order(&candidate, best).is_lt());
                    if earlier {
                        oldest = Some((candidate, Some(Arc::clone(&owner))));
                    }
                }
            }
        }
        let Some((candidate, owner)) = oldest else {
            return;
        };
        let key = candidate.2.clone();
        let client = if let Some(owner) = owner {
            let Some(mut manager) = owner.try_lock() else {
                return;
            };
            let activity = Arc::clone(&manager.diagnostics_activity);
            let active = activity.lock();
            if manager
                .idle_client_for_admission(request, false, active.active)
                .as_ref()
                != Some(&candidate)
            {
                return;
            }
            manager.detach_idle_client(&key)
        } else {
            self.detach_idle_client(&key)
        };
        Self::spawn_idle_lsp_reap(vec![(key, client)]);
    }

    pub(super) fn retire_capacity_slots(&mut self, key: Option<&ServerKey>) {
        self.retiring_capacity_slots
            .retain(|slot| slot.strong_count() > 0);
        let retiring = &mut self.retiring_capacity_slots;
        let retire = |slot: Arc<ServerCapacitySlot>| {
            slot.retiring.store(true, Ordering::Release);
            retiring.push(Arc::downgrade(&slot));
        };
        if let Some(key) = key {
            self.capacity_slots.remove(key).into_iter().for_each(retire);
        } else {
            self.capacity_slots
                .drain()
                .map(|(_, slot)| slot)
                .for_each(retire);
        }
    }
}

fn retirement_order(
    left: &(usize, Instant, ServerKey),
    right: &(usize, Instant, ServerKey),
) -> std::cmp::Ordering {
    left.0
        .cmp(&right.0)
        .then(left.1.cmp(&right.1))
        .then_with(|| server_key_sort(&left.2, &right.2))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::test_support::idle_fixture::{idle_hover_params, IdleLspFixture};

    #[test]
    fn inspect_admission_preserves_in_flight_requests() {
        let fixture = IdleLspFixture::with_manager_without_hover(
            crate::fake_lsp_test_helper::fake_server_binary,
            |_| {
                let mut manager = LspManager::new();
                manager.set_extra_env("AFT_FAKE_LSP_HOLD_HOVER", "1");
                Arc::new(parking_lot::Mutex::new(manager))
            },
        );
        let mut manager = fixture.lsp();
        let busy = manager
            .server_key_for_file(&fixture.busy, &fixture.config)
            .unwrap();
        let idle = manager
            .server_key_for_file(&fixture.idle, &fixture.config)
            .unwrap();
        let _hover = manager
            .clients
            .get_mut(&busy)
            .unwrap()
            .start_request::<lsp_types::request::HoverRequest>(idle_hover_params(&fixture.busy))
            .unwrap();
        assert!(manager.clients[&busy].has_pending_requests());
        let files = HashMap::from([(busy.clone(), 1), (idle.clone(), 20)]);
        let protected = HashSet::new();
        let pass = InspectCapacity {
            files: &files,
            protected: &protected,
        };
        let next = ServerKey {
            kind: ServerKind::Yaml,
            root: idle.root.clone(),
        };
        let Err(refusal) = manager.reserve_server_capacity(
            &next,
            2,
            2,
            true,
            Some(AdmissionRequest::Inspect(&pass)),
        ) else {
            panic!("retirement must count against the cap until the child exits");
        };
        assert!(refusal.retiring.is_some());
        assert!(
            manager.clients.contains_key(&busy),
            "in-flight hover protects even the smallest producer"
        );
        assert!(!manager.clients.contains_key(&idle));
    }

    #[test]
    fn head_inspect_cannot_reclaim_a_workers_active_diagnostics_slot() {
        let shared = Arc::new(parking_lot::Mutex::new(ServerCapacity::default()));
        let (startup_finished_tx, startup_finished_rx) = crossbeam_channel::bounded(2);
        let worker =
            IdleLspFixture::with_manager(crate::fake_lsp_test_helper::fake_server_binary, |_| {
                let manager = Arc::new(parking_lot::Mutex::new(LspManager::new()));
                manager.lock().set_server_capacity(Arc::clone(&shared));
                manager
                    .lock()
                    .enable_background_document_pulls(Arc::downgrade(&manager));
                manager
                    .lock()
                    .note_rust_analyzer_session(RustAnalyzerSession::Worker);
                manager.lock().startup_finished_hook =
                    Some(Arc::new(move || startup_finished_tx.send(()).unwrap()));
                manager
            });
        // The fixture can publish both clients before the startup threads are
        // done taking the worker's manager lock. Head admission skips a locked
        // peer, so wait for both publishers to release it before testing the guard.
        let deadline = Instant::now() + Duration::from_secs(60);
        for _ in 0..2 {
            startup_finished_rx
                .recv_deadline(deadline)
                .expect("both startup publishers must finish");
        }
        let activity = worker.lsp().diagnostics_activity();
        let guard = DiagnosticsActivityGuard::begin(&activity);
        let idle = worker
            .lsp()
            .server_key_for_file(&worker.idle, &worker.config)
            .unwrap();
        assert!(
            !worker.lsp().clients[&idle].has_pending_requests(),
            "the worker is between LSP requests"
        );
        let mut head = LspManager::new();
        head.set_server_capacity(shared);
        let files = HashMap::new();
        let protected = HashSet::new();
        let pass = InspectCapacity {
            files: &files,
            protected: &protected,
        };
        let next = ServerKey {
            kind: ServerKind::Yaml,
            root: "head-root".into(),
        };
        let Err(refusal) =
            head.reserve_server_capacity(&next, 2, 2, true, Some(AdmissionRequest::Inspect(&pass)))
        else {
            panic!("the worker already uses both process slots");
        };
        assert!(
            refusal.retiring.is_none(),
            "a busy worker's clients are not retireable"
        );
        assert_eq!(worker.lsp().server_count(), 2);
        drop(guard);
        let Err(refusal) =
            head.reserve_server_capacity(&next, 2, 2, true, Some(AdmissionRequest::Inspect(&pass)))
        else {
            panic!("the old child still counts until it exits");
        };
        assert!(
            refusal.retiring.is_some(),
            "an idle worker can now make room"
        );
    }

    #[test]
    fn server_capacity_release_during_admission_preserves_idle_clients() {
        let fixture = IdleLspFixture::with_manager_without_hover(
            crate::fake_lsp_test_helper::fake_server_binary,
            |_| Arc::new(parking_lot::Mutex::new(LspManager::new())),
        );
        let mut manager = fixture.lsp();
        let key = |root: &str| ServerKey {
            kind: ServerKind::Rust,
            root: root.into(),
        };
        let old = key("retiring-root");
        let retiring = manager.make_server_capacity(&old, 8, 3).unwrap();
        manager.capacity_slots.insert(old.clone(), retiring.clone());
        manager.retire_capacity_slots(Some(&old));
        let released = Arc::downgrade(&retiring);
        let retiring = parking_lot::Mutex::new(Some(retiring));
        manager.set_retry_clock(RetryClock::from_fn(move || {
            // Admission reads the retry clock to rate-limit warnings, after
            // counting slots but before deciding whether to evict a client.
            drop(retiring.lock().take());
            Instant::now()
        }));

        let next = key("requesting-root");
        let _ = manager.make_server_capacity(&next, 8, 3);
        assert!(
            released.upgrade().is_none(),
            "the retiring slot was released"
        );
        assert_eq!(manager.clients.len(), 2, "no second eviction is needed");
        assert!(manager.make_server_capacity(&next, 8, 3).is_ok());
    }

    #[test]
    fn server_capacity_waits_only_if_retirement_can_make_room() {
        let mut manager = LspManager::new();
        let key = |root: &str| ServerKey {
            kind: ServerKind::Rust,
            root: root.into(),
        };
        let old = key("retiring-root");
        let retiring = manager.make_server_capacity(&old, 2, 2).unwrap();
        manager.capacity_slots.insert(old.clone(), retiring.clone());
        manager.retire_capacity_slots(Some(&old));
        let live = manager
            .make_server_capacity(&key("live-root"), 2, 2)
            .unwrap();
        let next = key("requesting-root");

        let Err(refusal) = manager.reserve_server_capacity(&next, 2, 1, true, None) else {
            panic!("the live slot fills the process limit");
        };
        assert!(refusal.retiring.is_none());

        drop(live);
        let Err(refusal) = manager.reserve_server_capacity(&next, 2, 1, true, None) else {
            panic!("the retiring slot is still held by its child");
        };
        let event = refusal.retiring.expect("retirement can now make room");
        drop(retiring);
        assert!(event.wait_for_release(Instant::now() + Duration::from_secs(15)));
        assert!(manager
            .reserve_server_capacity(&next, 2, 1, true, None)
            .is_ok());
    }
}

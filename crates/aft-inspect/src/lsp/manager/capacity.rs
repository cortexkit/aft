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
    slog_warn!(
        "language server limit reached (lsp.max_servers={limit}); deferred {} root={} scope={scope}; slot holders: [{holders}]",
        key.kind.id_str(),
        key.root.display(),
    );
}

impl LspManager {
    pub(super) fn begin_file_server_start(
        &mut self,
        def: &ServerDef,
        key: &ServerKey,
        file_path: &Path,
        config: &Config,
    ) -> FileServerStart {
        self.admit_file_server_start(def, key, file_path, config, false)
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
    ) -> FileServerStart {
        self.finish_rust_analyzer_promotion();
        self.publish_completed_starts();
        if self.is_quiesced() {
            return FileServerStart::Failed(ServerAttemptResult::ProjectClosed);
        }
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
        match self.prepare_spawn_with_folders(def, &key.root, file_path, config, &installer.folders)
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
                        pending_notifications: HashSet::new(),
                        removed_during_replay: HashSet::new(),
                        replay_pid: None,
                    },
                );
                FileServerStart::Spawn(Box::new(prepared))
            }
            Err(error) => {
                self.capacity_slots.remove(key);
                FileServerStart::Failed(self.record_file_start_failure(
                    def,
                    key,
                    prepare_failure(error),
                ))
            }
        }
    }

    /// The same eligibility as idle reaping, without an age threshold.
    fn oldest_idle_client(&self) -> Option<(Instant, ServerKey)> {
        self.clients
            .iter()
            .filter(|(key, client)| {
                !self.starting.contains_key(*key) && !client.has_pending_requests()
            })
            .map(|(key, client)| (client.last_used_at(), key.clone()))
            .min_by(|(left_time, left), (right_time, right)| {
                left_time
                    .cmp(right_time)
                    .then_with(|| server_key_sort(left, right))
            })
    }

    fn capacity_failure(max_servers: usize) -> StartFailure {
        StartFailure {
            error: LspError::ServerNotReady(format!("language server limit reached (lsp.max_servers={max_servers}); all running servers are starting or have pending requests")),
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
        self.reserve_server_capacity(key, max_servers, process_limit, false)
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
    ) -> Result<Arc<ServerCapacitySlot>, CapacityRefusal> {
        // A project's stricter budget applies only to that root, not its peers.
        self.retiring_capacity_slots
            .retain(|slot| slot.strong_count() > 0);
        let shared = Arc::clone(&self.capacity);
        let mut capacity = shared.lock();
        capacity.slots.retain(|slot| slot.strong_count() > 0);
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
            let retiring = if wait_for_retiring && local_live < max_servers {
                self.retiring_capacity(&capacity, process_limit, local_full, shared_full)
            } else {
                None
            };
            if retiring.is_none() {
                self.retire_client_for_admission(&capacity, local_full);
            }
            drop(capacity);
            if let Some(holders) = holders {
                warn_at_capacity(key, limit, local_full, holders);
            }
            return Err(CapacityRefusal {
                failure: Self::capacity_failure(limit),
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
        process_limit: usize,
        local_full: bool,
        shared_full: bool,
    ) -> Option<RetiringCapacity> {
        let mut releases = Vec::new();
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

    fn retire_client_for_admission(&mut self, capacity: &ServerCapacity, local_full: bool) {
        // Both limits check for a shutdown already in flight, even across roots.
        if capacity.slots.iter().any(|slot| {
            slot.upgrade()
                .is_some_and(|slot| slot.retiring.load(Ordering::Acquire))
        }) {
            return;
        }
        let mut oldest = self
            .oldest_idle_client()
            .map(|(time, key)| (time, key, None));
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
                if let Some((time, key)) = manager.oldest_idle_client() {
                    let earlier = oldest.as_ref().is_none_or(|(best_time, best_key, _)| {
                        time.cmp(best_time)
                            .then_with(|| server_key_sort(&key, best_key))
                            .is_lt()
                    });
                    if earlier {
                        oldest = Some((time, key, Some(Arc::clone(&owner))));
                    }
                }
            }
        }
        let Some((time, key, owner)) = oldest else {
            return;
        };
        let client = if let Some(owner) = owner {
            let Some(mut manager) = owner.try_lock() else {
                return;
            };
            if manager.oldest_idle_client().as_ref() != Some(&(time, key.clone())) {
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

#[cfg(test)]
mod tests {
    use super::*;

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

        let Err(refusal) = manager.reserve_server_capacity(&next, 2, 1, true) else {
            panic!("the live slot fills the process limit");
        };
        assert!(refusal.retiring.is_none());

        drop(live);
        let Err(refusal) = manager.reserve_server_capacity(&next, 2, 1, true) else {
            panic!("the retiring slot is still held by its child");
        };
        let event = refusal.retiring.expect("retirement can now make room");
        drop(retiring);
        assert!(event.wait_for_release(Instant::now() + Duration::from_secs(1)));
        assert!(manager.reserve_server_capacity(&next, 2, 1, true).is_ok());
    }
}

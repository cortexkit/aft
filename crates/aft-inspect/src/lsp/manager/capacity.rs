use super::*;
use std::sync::atomic::Ordering;

const CAPACITY_WARN_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Debug)]
pub(in crate::lsp) struct ServerCapacitySlot {
    key: ServerKey,
    retiring: AtomicBool,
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

    /// Reserve a slot under the manager lock before spawning. The shared lock
    /// serializes admission across roots. At capacity, start one idle shutdown
    /// if possible and return a transient refusal until a child exits.
    pub(super) fn make_server_capacity(
        &mut self,
        key: &ServerKey,
        max_servers: usize,
        process_limit: usize,
    ) -> Result<Arc<ServerCapacitySlot>, StartFailure> {
        // A project's stricter budget applies only to that root, not its peers.
        self.retiring_capacity_slots
            .retain(|slot| slot.strong_count() > 0);
        let shared = Arc::clone(&self.capacity);
        let mut capacity = shared.lock();
        capacity.slots.retain(|slot| slot.strong_count() > 0);
        capacity
            .managers
            .retain(|manager| manager.strong_count() > 0);
        let local_full = self.server_count() + self.retiring_capacity_slots.len() >= max_servers;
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
            self.retire_client_for_admission(&capacity, local_full);
            drop(capacity);
            if let Some(holders) = holders {
                warn_at_capacity(key, limit, local_full, holders);
            }
            return Err(Self::capacity_failure(limit));
        }
        let slot = Arc::new(ServerCapacitySlot {
            key: key.clone(),
            retiring: AtomicBool::new(false),
        });
        capacity.slots.push(Arc::downgrade(&slot));
        Ok(slot)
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

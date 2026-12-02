use super::*;
use std::sync::atomic::Ordering;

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
            // Both limit paths must detect a client already shutting down
            // before starting another shutdown, even across project roots.
            if capacity.slots.iter().any(|slot| {
                slot.upgrade()
                    .is_some_and(|slot| slot.retiring.load(Ordering::Acquire))
            }) {
                return Err(Self::capacity_failure(limit));
            }
            if local_full {
                if let Some((_, key)) = self.oldest_idle_client() {
                    let client = self.detach_idle_client(&key);
                    Self::spawn_idle_lsp_reap(vec![(key, client)]);
                }
                return Err(Self::capacity_failure(limit));
            }
            let mut oldest = self
                .oldest_idle_client()
                .map(|(time, key)| (time, key, None));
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
            let (time, key, owner) = oldest.ok_or_else(|| Self::capacity_failure(process_limit))?;
            let client = if let Some(owner) = owner {
                let mut manager = owner
                    .try_lock()
                    .ok_or_else(|| Self::capacity_failure(process_limit))?;
                if manager.oldest_idle_client().as_ref() != Some(&(time, key.clone())) {
                    return Err(Self::capacity_failure(process_limit));
                }
                manager.detach_idle_client(&key)
            } else {
                self.detach_idle_client(&key)
            };
            Self::spawn_idle_lsp_reap(vec![(key, client)]);
            return Err(Self::capacity_failure(process_limit));
        }
        let slot = Arc::new(ServerCapacitySlot::default());
        capacity.slots.push(Arc::downgrade(&slot));
        Ok(slot)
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

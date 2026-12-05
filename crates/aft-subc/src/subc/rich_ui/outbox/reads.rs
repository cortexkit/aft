//! Process-local pull copies, independent of ownership during a push attempt.
//! Announced records also have a protected database fallback in display::store.
use std::collections::HashMap;
use std::time::{Duration, Instant};

pub const MIN_READ_WINDOW: Duration = Duration::from_secs(10 * 60);

pub struct ReadEntry {
    arguments: Vec<u8>,
    weight: usize,
    admitted: Instant,
    push_live: bool,
    announced: Option<Instant>,
    next: Instant,
    delay: Duration,
}

impl ReadEntry {
    fn readable_at(&self, now: Instant) -> bool {
        let before_expiry = now.duration_since(self.admitted) < super::EXPIRY;
        match self.announced {
            Some(at) => (self.push_live && before_expiry) || now <= at + MIN_READ_WINDOW,
            None => before_expiry,
        }
    }
}

#[derive(Default)]
pub struct ReadCache {
    pub entries: HashMap<String, ReadEntry>,
    pub bytes: usize,
}

impl ReadCache {
    pub fn insert(&mut self, id: String, arguments: Vec<u8>, weight: usize, now: Instant) {
        self.prune(now);
        // Preserve the first bytes and announcement when an identical key is
        // offered again; a push retry must not reset the pull retention window.
        if self.entries.contains_key(&id) {
            return;
        }
        while self.entries.len() >= super::MAX_CALLS * 3
            || self.bytes.saturating_add(weight) > super::MAX_BYTES
        {
            let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.admitted)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            let reason = if self.entries.len() >= super::MAX_CALLS * 3 {
                "display_read_count"
            } else {
                "display_read_bytes"
            };
            self.remove(&oldest, now, Some(reason));
        }
        self.bytes += weight;
        self.entries.insert(
            id,
            ReadEntry {
                arguments,
                weight,
                admitted: now,
                push_live: true,
                announced: None,
                next: now,
                delay: Duration::from_secs(1),
            },
        );
    }

    fn remove(&mut self, id: &str, now: Instant, reason: Option<&'static str>) {
        if let Some(entry) = self.entries.remove(id) {
            self.bytes -= entry.weight;
            if entry.announced.is_some_and(|at| now < at + MIN_READ_WINDOW) {
                if let Some(reason) = reason {
                    crate::late_result_bus::display_read_evicted_early(reason);
                }
            }
        }
    }

    pub(super) fn shed(&mut self, id: &str, now: Instant) {
        self.remove(id, now, Some("display_detail_shed"));
    }

    pub fn push_finished(&mut self, id: &str, now: Instant) {
        if let Some(entry) = self.entries.get_mut(id) {
            entry.push_live = false;
        }
        self.prune(now);
    }

    pub fn prune(&mut self, now: Instant) {
        self.entries.retain(|_, entry| {
            let keep = entry.readable_at(now);
            if !keep {
                self.bytes -= entry.weight;
            }
            keep
        });
    }

    pub fn read(&self, id: &str, now: Instant) -> Option<Vec<u8>> {
        let entry = self.entries.get(id)?;
        entry.readable_at(now).then(|| entry.arguments.clone())
    }

    pub fn due(&mut self, now: Instant) -> Option<String> {
        self.prune(now);
        self.entries
            .iter()
            .filter(|(_, entry)| entry.announced.is_none() && entry.next <= now)
            .min_by_key(|(_, entry)| entry.next)
            .map(|(id, _)| id.clone())
    }

    pub fn published(&mut self, id: &str, success: bool, now: Instant) {
        if let Some(entry) = self.entries.get_mut(id) {
            if success {
                entry.announced = Some(now);
            } else {
                entry.next = now + entry.delay;
                entry.delay = (entry.delay * 2).min(Duration::from_secs(60));
            }
        }
    }
}

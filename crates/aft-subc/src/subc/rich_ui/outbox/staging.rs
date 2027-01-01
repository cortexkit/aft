//! Ordinary records keep their place in the wake queue even after SQLite takes
//! over ownership of the bytes. Notices use a separate, higher-priority queue.
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

const MAX_PENDING: usize = 2_048;
const MAX_BYTES: usize = 16 * 1024 * 1024;
const GROUP: usize = 32;
const RETRY: Duration = Duration::from_secs(1);

pub(in crate::subc::rich_ui) type Write = (String, Arc<Vec<u8>>);

struct Pending {
    id: String,
    bytes: Option<Arc<Vec<u8>>>,
    expires: Instant,
}

#[derive(Default)]
pub(in crate::subc::rich_ui) struct Staging {
    queue: VecDeque<Pending>,
    bytes: usize,
    publish_after: Option<Instant>,
    lost: usize,
    last_loss: Option<Instant>,
    pub closing: bool,
    pub wake: Arc<tokio::sync::Notify>,
}

impl Staging {
    pub(in crate::subc::rich_ui) fn unstored(&self) -> bool {
        self.queue.back().is_some_and(|entry| entry.bytes.is_some())
    }

    pub(super) fn insert(&mut self, id: String, bytes: Vec<u8>, now: Instant) {
        if self.queue.iter().any(|entry| entry.id == id) {
            return;
        }
        if self.closing
            || self.queue.len() >= MAX_PENDING
            || self.bytes.saturating_add(bytes.len()) > MAX_BYTES
        {
            self.lose(1, now);
            self.wake.notify_one();
            return;
        }
        self.bytes += bytes.len();
        self.queue.push_back(Pending {
            id,
            bytes: Some(Arc::new(bytes)),
            expires: now + super::EXPIRY,
        });
        self.wake.notify_one();
    }

    pub(in crate::subc::rich_ui) fn read(&self, id: &str, now: Instant) -> Option<Vec<u8>> {
        let entry = self.queue.iter().find(|entry| entry.id == id)?;
        if now >= entry.expires {
            return None;
        }
        entry.bytes.as_deref().cloned()
    }

    pub(in crate::subc::rich_ui) fn batch(&mut self, now: Instant) -> Vec<Write> {
        let mut expired = 0;
        self.queue.retain(|entry| {
            if now >= entry.expires {
                self.bytes -= entry.bytes.as_ref().map_or(0, |bytes| bytes.len());
                expired += 1;
                return false;
            }
            true
        });
        self.lose(expired, now);
        self.queue
            .iter()
            .filter_map(|entry| {
                entry
                    .bytes
                    .as_ref()
                    .map(|bytes| (entry.id.clone(), bytes.clone()))
            })
            .take(GROUP)
            .collect()
    }

    pub(in crate::subc::rich_ui) fn stored(&mut self, count: usize) {
        // A single worker stages records. Admissions append at the tail,
        // and the publisher removes only already-stored records at the head.
        for entry in self
            .queue
            .iter_mut()
            .filter(|entry| entry.bytes.is_some())
            .take(count)
        {
            self.bytes -= entry.bytes.take().expect("pending bytes").len();
        }
    }

    pub(in crate::subc::rich_ui) fn due(&self, now: Instant) -> Option<String> {
        self.queue
            .front()
            .filter(|entry| {
                entry.bytes.is_none()
                    && now < entry.expires
                    && self.publish_after.is_none_or(|t| t <= now)
            })
            .map(|entry| entry.id.clone())
    }

    pub(in crate::subc::rich_ui) fn published(&mut self, id: &str, success: bool, now: Instant) {
        if self
            .queue
            .front()
            .is_some_and(|entry| entry.id == id && entry.bytes.is_none())
        {
            if success {
                self.queue.pop_front();
            }
            self.publish_after = (!success).then(|| now + RETRY);
        }
    }

    fn lose(&mut self, count: usize, now: Instant) {
        if count != 0 {
            self.lost = self.lost.saturating_add(count);
            self.last_loss = Some(now);
        }
    }

    pub(in crate::subc::rich_ui) fn report(&mut self, now: Instant, stopping: bool) -> usize {
        if stopping {
            self.lost = self.lost.saturating_add(self.queue.len());
        }
        if stopping
            || self
                .last_loss
                .is_some_and(|at| now.duration_since(at) >= RETRY)
        {
            self.last_loss = None;
            std::mem::take(&mut self.lost)
        } else {
            0
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn display_staging_reports_one_count_for_capacity_and_expiry_losses() {
        let mut staging = Staging::default();
        let now = Instant::now();
        for n in 0..MAX_PENDING + 2 {
            staging.insert(n.to_string(), vec![0], now);
        }
        assert_eq!(staging.report(now, false), 0);
        assert_eq!(staging.report(now + RETRY, false), 2);
        assert_eq!(staging.report(now + RETRY, false), 0);
        let expiry = now + super::super::EXPIRY;
        assert!(staging.batch(expiry).is_empty());
        assert_eq!(staging.report(expiry + RETRY, false), MAX_PENDING);
    }
}

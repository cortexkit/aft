//! Prepared sources for matching-line selection, shared by every request of
//! the process and addressed by content.

use super::*;
use crate::memory::MemoryEstimate;

/// The process's cache of prepared sources.
pub(super) fn shared() -> &'static MatchingSourceCache {
    static CACHE: std::sync::OnceLock<MatchingSourceCache> = std::sync::OnceLock::new();
    CACHE.get_or_init(|| MatchingSourceCache::new(32 * 1024 * 1024))
}

/// What the process's cache holds, for the memory census.
pub(crate) fn owner_memory() -> MemoryEstimate {
    shared().owner_memory()
}

pub(super) struct MatchingSourceEntry {
    source: Arc<std::sync::OnceLock<Arc<MatchingSource>>>,
    used: u64,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct MatchingSourceState {
    pub(super) entries: HashMap<blake3::Hash, MatchingSourceEntry>,
    clock: u64,
    pub(super) bytes: usize,
}

impl MatchingSourceState {
    fn evict_oldest(&mut self) {
        let _evict = waits::time(waits::SearchWait::MatchingEvict);
        if let Some(digest) = self
            .entries
            .iter()
            .min_by_key(|(_, entry)| entry.used)
            .map(|(digest, _)| *digest)
        {
            let entry = self.entries.remove(&digest).expect("selected cache entry");
            self.bytes -= entry.bytes;
        }
    }
}

pub(super) struct MatchingSourceCache {
    pub(super) state: parking_lot::Mutex<MatchingSourceState>,
    max_bytes: usize,
    #[cfg(test)]
    pub(super) preparations: std::sync::atomic::AtomicUsize,
}

impl MatchingSourceCache {
    pub(super) fn new(max_bytes: usize) -> Self {
        Self {
            state: parking_lot::Mutex::new(MatchingSourceState::default()),
            max_bytes,
            #[cfg(test)]
            preparations: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(super) fn prepare(&self, source: &str) -> Arc<MatchingSource> {
        let digest = waits::timed(waits::SearchWait::MatchingDigest, || {
            blake3::hash(source.as_bytes())
        });
        // As the exact preparation cache: an unfilled placeholder found here
        // means another request is preparing the same source.
        let (cell, another_preparing) = {
            let mut state = waits::timed(waits::SearchWait::MatchingCacheLock, || {
                waits::timed(waits::SearchWait::PrepareCache, || self.state.lock())
            });
            state.clock = state.clock.wrapping_add(1);
            let clock = state.clock;
            if let Some(entry) = state.entries.get_mut(&digest) {
                entry.used = clock;
                if let Some(prepared) = entry.source.get() {
                    return Arc::clone(prepared);
                }
                (Arc::clone(&entry.source), true)
            } else {
                // Bound in-flight placeholders as well as completed entries;
                // normalization and trigram work never hold the map lock.
                if state.entries.len() >= 1024 {
                    state.evict_oldest();
                }
                let cell = Arc::new(std::sync::OnceLock::new());
                state.entries.insert(
                    digest,
                    MatchingSourceEntry {
                        source: Arc::clone(&cell),
                        used: clock,
                        bytes: 0,
                    },
                );
                (cell, false)
            }
        };
        let other_wait = another_preparing.then(|| waits::time(waits::SearchWait::PrepareCache));
        let mut source_wait = Some(waits::time(waits::SearchWait::MatchingSourceWait));
        let prepared = cell.get_or_init(|| {
            source_wait = None;
            let _normalize = waits::time(waits::SearchWait::MatchingNormalize);
            #[cfg(test)]
            self.preparations
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            Arc::new(MatchingSource::new(source))
        });
        drop(source_wait);
        drop(other_wait);
        let retained_bytes = prepared.retained_bytes();
        let mut state = waits::timed(waits::SearchWait::MatchingCacheLock, || {
            waits::timed(waits::SearchWait::PrepareCache, || self.state.lock())
        });
        if let Some(entry) = state.entries.get_mut(&digest) {
            if Arc::ptr_eq(&entry.source, &cell) && entry.bytes == 0 {
                entry.bytes = retained_bytes;
                state.bytes += retained_bytes;
            }
        }
        while state.bytes > self.max_bytes {
            state.evict_oldest();
        }
        Arc::clone(prepared)
    }

    fn owner_memory(&self) -> MemoryEstimate {
        let Some(state) = self.state.try_lock() else {
            return MemoryEstimate::busy();
        };
        let slots = state.entries.capacity() * size_of::<(blake3::Hash, MatchingSourceEntry)>();
        // The budget charges a source as if its line trigrams were built.
        MemoryEstimate::partial((state.bytes + slots) as u64)
            .count("entries", state.entries.len())
            .count("budget_charge_bytes", state.bytes)
            .count("budget_bytes", self.max_bytes)
            .gap("container_bookkeeping")
    }
}

#[cfg(test)]
mod census_tests {
    use super::*;

    #[test]
    fn owner_census_counts_prepared_sources_without_waiting() {
        let cache = MatchingSourceCache::new(1024 * 1024);
        assert_eq!(cache.owner_memory().estimated_bytes, Some(0));
        let source = "fn alpha_beta() {}\n".repeat(200);
        cache.prepare(&source);
        let held = cache.owner_memory();
        assert_eq!(held.counts["entries"], 1);
        assert!(held.estimated_bytes.unwrap() >= source.len() as u64);
        let _locked = cache.state.lock();
        assert_eq!(cache.owner_memory().status, "busy");
    }
}

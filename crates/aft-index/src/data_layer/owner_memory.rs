//! Lifetime counters for objects that may outlive their root's census row.

use crate::memory::MemoryEstimate;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::Mutex;
use std::time::Instant;

pub(super) static CHECKOUTS: LiveOwners = LiveOwners::new();
pub(super) static ENGINES: LiveOwners = LiveOwners::new();
pub(super) static GENERATIONS: LiveOwners = LiveOwners::new();

/// Shared unpublished text and trigrams, left out of the root estimates.
pub fn unpublished_overlay_memory() -> MemoryEstimate {
    super::checkout::overlay_contents::owner_memory()
}

pub(super) struct LiveOwners {
    count: AtomicU64,
    bytes: AtomicU64,
}

impl LiveOwners {
    const fn new() -> Self {
        Self {
            count: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
        }
    }

    pub(super) fn track(&'static self, bytes: u64) -> LiveOwner {
        self.count.fetch_add(1, Relaxed);
        self.bytes.fetch_add(bytes, Relaxed);
        LiveOwner {
            owners: self,
            bytes: AtomicU64::new(bytes),
        }
    }

    fn memory(&self, gap: &'static str) -> MemoryEstimate {
        MemoryEstimate::partial(self.bytes.load(Relaxed))
            .count_u64("entries", self.count.load(Relaxed))
            .gap(gap)
    }
}

pub(super) struct LiveOwner {
    owners: &'static LiveOwners,
    bytes: AtomicU64,
}

impl LiveOwner {
    pub(super) fn set_bytes(&self, bytes: u64) {
        let previous = self.bytes.swap(bytes, Relaxed);
        self.owners
            .bytes
            .fetch_add(bytes.wrapping_sub(previous), Relaxed);
    }

    pub(super) fn bytes(&self) -> u64 {
        self.bytes.load(Relaxed)
    }
}

impl Drop for LiveOwner {
    fn drop(&mut self) {
        self.owners.bytes.fetch_sub(*self.bytes.get_mut(), Relaxed);
        self.owners.count.fetch_sub(1, Relaxed);
    }
}

static DROP_QUEUE: DropQueue = DropQueue::new();

struct DropQueue {
    next: AtomicU64,
    jobs: Mutex<BTreeMap<u64, (Instant, Option<u64>)>>,
}

impl DropQueue {
    const fn new() -> Self {
        Self {
            next: AtomicU64::new(0),
            jobs: Mutex::new(BTreeMap::new()),
        }
    }

    fn track(&'static self, bytes: Option<u64>) -> DetachedDrop {
        let id = self.next.fetch_add(1, Relaxed);
        self.jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, (Instant::now(), bytes));
        DetachedDrop { queue: self, id }
    }

    fn memory(&self) -> MemoryEstimate {
        let Ok(jobs) = self.jobs.try_lock() else {
            return MemoryEstimate::busy();
        };
        let bytes = jobs
            .values()
            .filter_map(|(_, bytes)| *bytes)
            .fold(0u64, u64::saturating_add);
        let oldest = jobs
            .values()
            .map(|(start, _)| start.elapsed())
            .max()
            .unwrap_or_default();
        MemoryEstimate::partial(bytes)
            .count("entries", jobs.len())
            .count_u64(
                "oldest_age_ms",
                u64::try_from(oldest.as_millis()).unwrap_or(u64::MAX),
            )
            .count(
                "unmeasured_entries",
                jobs.values().filter(|(_, bytes)| bytes.is_none()).count(),
            )
            .gap("unwalked_checkout_payload_and_non_checkout_resources")
    }
}

/// Held until a detached cleanup drops the resources, including failed spawns.
pub struct DetachedDrop {
    queue: &'static DropQueue,
    id: u64,
}

impl Drop for DetachedDrop {
    fn drop(&mut self) {
        self.queue
            .jobs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(&self.id);
    }
}

pub fn track_detached_drop(bytes: Option<u64>) -> DetachedDrop {
    DROP_QUEUE.track(bytes)
}

/// Checkout totals reuse existing walks. Generation bytes are only the cheap
/// storage estimate collected when a publication is opened.
pub fn retained_memory() -> [MemoryEstimate; 4] {
    [
        CHECKOUTS.memory("unwalked_checkout_payload_and_detached_worker_state"),
        ENGINES.memory("unwalked_engine_payload_and_shared_engine_storage"),
        GENERATIONS.memory("generation_state_and_shared_index_payloads"),
        DROP_QUEUE.memory(),
    ]
}

/// The names every checkout's per-file lists share. The lists' own figures
/// leave them out.
pub fn path_names_memory() -> MemoryEstimate {
    let names = aft_store::names::memory();
    let bytes = u64::try_from(names.bytes).unwrap_or(u64::MAX);
    let memory = if names.locked_parts == 0 {
        MemoryEstimate::estimated(bytes)
    } else {
        MemoryEstimate::partial(bytes)
            .count("locked_parts", names.locked_parts)
            .gap("locked_parts")
    };
    memory.count("entries", names.names)
}

/// The parts of the checkouts' per-file lists that equal lists share: where
/// each file's stored graph is, its chunks with a vector, and its symbols. The
/// checkouts' own rows count only where those parts are. The members that
/// meaning searches prepared last are counted here too.
pub fn file_lists_memory() -> MemoryEstimate {
    let graph = super::graph_store::file_lists_memory();
    let vectors = super::vectors::member_lists_memory();
    let symbols = crate::parser::settled_symbols::memory();
    let busy = [graph.is_none(), vectors.is_none(), symbols.is_none()];
    let (members, prepared) = vectors.unwrap_or_default();
    let lists = [
        graph.unwrap_or_default(),
        members,
        symbols.unwrap_or_default(),
    ];
    let bytes = lists.iter().map(|list| list.bytes).sum::<usize>() + prepared;
    let bytes = u64::try_from(bytes).unwrap_or(u64::MAX);
    let memory = if busy.contains(&true) {
        MemoryEstimate::partial(bytes).gap("lists_busy")
    } else {
        MemoryEstimate::estimated(bytes)
    };
    memory
        .count("entries", lists.iter().map(|list| list.blocks).sum())
        .count("graph_bytes", lists[0].bytes)
        .count("vector_bytes", lists[1].bytes)
        .count("symbol_bytes", lists[2].bytes)
        .count("prepared_member_bytes", prepared)
}

/// What meaning search finds a repository's vectors by, shared by every
/// checkout that reads the same segments. The checkouts' own rows leave it
/// out.
pub fn vector_indexes_memory() -> MemoryEstimate {
    super::vectors::stored_vectors_memory()
}

/// What the call-graph engines read of the stored graph's files, shared by
/// every engine that reads the same. Its checkouts' rows leave it out.
pub fn callgraph_files_memory() -> MemoryEstimate {
    super::shared_files::memory()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_census_tracks_live_objects_and_detached_drops_until_release() {
        static LIVE: LiveOwners = LiveOwners::new();
        static QUEUE: DropQueue = DropQueue::new();
        let a = LIVE.track(80);
        let b = LIVE.track(100);
        b.set_bytes(120);
        assert_eq!(LIVE.memory("test").counts["entries"], 2);
        assert_eq!(LIVE.memory("test").estimated_bytes, Some(200));
        let ticket = QUEUE.track(Some(a.bytes()));
        let unknown = QUEUE.track(None);
        {
            let mut jobs = QUEUE.jobs.lock().unwrap();
            jobs.get_mut(&ticket.id).unwrap().0 -= std::time::Duration::from_secs(2);
            assert_eq!(QUEUE.memory().status, "busy");
        }
        let held = QUEUE.memory();
        assert_eq!(held.counts["entries"], 2);
        assert_eq!(held.counts["unmeasured_entries"], 1);
        assert!(held.counts["oldest_age_ms"] >= 2000);
        assert_eq!(held.estimated_bytes, Some(80));
        drop((a, ticket));
        assert_eq!(LIVE.memory("test").estimated_bytes, Some(120));
        assert_eq!(QUEUE.memory().counts["entries"], 1);
        drop((b, unknown));
        assert_eq!(QUEUE.memory().counts["oldest_age_ms"], 0);
        assert_eq!(QUEUE.memory().estimated_bytes, Some(0));
        assert_eq!(LIVE.memory("test").counts["entries"], 0);
    }
}

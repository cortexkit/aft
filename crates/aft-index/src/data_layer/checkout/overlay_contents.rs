//! Unpublished content shared by all checkouts that still need it.

use super::{ContentKey, ContentTrigrams};
use crate::memory::MemoryEstimate;
use aft_store::heap::{hash_table_bytes, heap_bytes_of, HeapBytes, Seen, COUNTS};
use std::collections::HashMap;
use std::mem::size_of;
use std::sync::{Arc, Mutex, OnceLock, Weak};

const SHARDS: usize = 32;
const SWEEP_INTERVAL: usize = 256;

static TRIGRAMS: Registry<ContentTrigrams> = Registry::new();
static SOURCES: Registry<Vec<u8>> = Registry::new();

pub(super) fn trigrams(key: ContentKey, bytes: &[u8]) -> Arc<ContentTrigrams> {
    TRIGRAMS.share(key, || ContentTrigrams::of(bytes))
}

pub(super) fn source(key: ContentKey, bytes: Vec<u8>) -> Arc<Vec<u8>> {
    SOURCES.share(key, || bytes)
}

struct Registry<T>([OnceLock<Mutex<Shard<T>>>; SHARDS]);

struct Shard<T> {
    entries: HashMap<ContentKey, (Weak<T>, usize)>,
    inserted: usize,
}

impl<T: HeapBytes> Registry<T> {
    const fn new() -> Self {
        Self([const { OnceLock::new() }; SHARDS])
    }

    fn share(&self, key: ContentKey, make: impl FnOnce() -> T) -> Arc<T> {
        let shard = usize::from(key.digest().as_bytes()[0]) % SHARDS;
        let mut shard = self.0[shard]
            .get_or_init(|| {
                Mutex::new(Shard {
                    entries: HashMap::new(),
                    inserted: 0,
                })
            })
            .lock()
            .expect("no panics while sharing unpublished content");
        if let Some(value) = shard.entries.get(&key).and_then(|(weak, _)| weak.upgrade()) {
            return value;
        }
        if shard.inserted == SWEEP_INTERVAL {
            shard
                .entries
                .retain(|_, (weak, _)| weak.strong_count() != 0);
            if shard.entries.len().saturating_mul(4) < shard.entries.capacity() {
                shard.entries.shrink_to_fit();
            }
            shard.inserted = 0;
        }
        // Compute under the shard lock so two concurrent recordings don't both
        // generate the same trigrams. Search only reads the returned Arc.
        let value = Arc::new(make());
        shard
            .entries
            .insert(key, (Arc::downgrade(&value), heap_bytes_of(value.as_ref())));
        shard.inserted += 1;
        value
    }

    fn memory(&self, seen: &mut Seen) -> RegistryMemory {
        let mut memory = RegistryMemory::default();
        for shard in self.0.iter().filter_map(OnceLock::get) {
            let Ok(shard) = shard.try_lock() else {
                seen.contend();
                continue;
            };
            memory.bookkeeping += hash_table_bytes(
                shard.entries.capacity(),
                size_of::<(ContentKey, (Weak<T>, usize))>(),
            );
            for (weak, bytes) in shard.entries.values() {
                let arc_bytes = COUNTS + size_of::<T>();
                if weak.strong_count() != 0 {
                    memory.live += 1;
                    memory.payload += arc_bytes + bytes;
                } else {
                    // Weak holders leave the allocation header and inline
                    // object in place, but the vector's buffer is gone.
                    memory.bookkeeping += arc_bytes;
                }
            }
        }
        memory
    }
}

#[derive(Default)]
struct RegistryMemory {
    live: usize,
    payload: usize,
    bookkeeping: usize,
}

pub(in crate::data_layer) fn owner_memory() -> MemoryEstimate {
    let mut seen = Seen::new();
    let sources = SOURCES.memory(&mut seen);
    let trigrams = TRIGRAMS.memory(&mut seen);
    let bookkeeping = sources.bookkeeping + trigrams.bookkeeping;
    let bytes = (sources.payload + trigrams.payload + bookkeeping) as u64;
    let estimate = if seen.contended() == 0 {
        MemoryEstimate::estimated(bytes)
    } else {
        MemoryEstimate::partial(bytes).gap("locked_shards")
    };
    estimate
        .count("live_sources", sources.live)
        .count("live_trigrams", trigrams.live)
        .count("source_payload_bytes", sources.payload)
        .count("trigram_payload_bytes", trigrams.payload)
        .count("registry_bookkeeping_bytes", bookkeeping)
        .count("locked_shards", seen.contended())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unpublished_registry_computes_once_even_for_simultaneous_recordings() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let registry = Registry::new();
        let key = ContentKey::of(b"shared");
        let starts = AtomicUsize::new(0);
        let values = std::thread::scope(|scope| {
            let workers = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        registry.share(key, || {
                            starts.fetch_add(1, Ordering::Relaxed);
                            vec![0_u8; 1024]
                        })
                    })
                })
                .collect::<Vec<_>>();
            workers
                .into_iter()
                .map(|worker| worker.join().unwrap())
                .collect::<Vec<_>>()
        });
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        assert!(values.iter().all(|value| Arc::ptr_eq(value, &values[0])));
        let live = registry.memory(&mut Seen::new());
        assert_eq!(live.live, 1);
        assert_eq!(live.payload, heap_bytes_of(&values[0]));
        drop(values);
        let remaining = registry.memory(&mut Seen::new());
        assert_eq!(remaining.live, 0);
        assert_eq!(remaining.payload, 0);
        assert!(remaining.bookkeeping > live.bookkeeping);
    }
}

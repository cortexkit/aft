//! What call-graph engines read of a file from the stored graph, held once
//! for every engine of the process that reads the same.
//!
//! Most worktrees of a repository store the same facts about most files, and
//! an engine keeps what it computed from them for as long as it lives. The
//! first engine to compute a file's value lists it here under the key of the
//! stored bytes it was computed from; another that needs the value for the
//! same key takes that one instead of reading and computing it again. The
//! list holds nothing: a value goes with the last engine that keeps it.
//!
//! Two kinds of values are shared, each under a key that names everything it
//! depends on:
//!
//! - a file's parse, under its record's key: the content, the language with
//!   its grammar's version, and the extractor's version;
//! - a file's method-call inputs, under its fragment's key: that record, the
//!   path, and the bytes of the file's resolution in this checkout. Checkouts
//!   that hold the same content but resolved it differently have different
//!   fragments, and don't share.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, TryLockError, Weak};

use aft_store::content::RecordKey;
use aft_store::graph::FragmentKey;
use aft_store::heap::{hash_table_bytes, HeapBytes, Seen};

use super::callgraph::SiteFile;
use crate::callgraph_store::join::ParseBlob;
use crate::memory::MemoryEstimate;

static PARSES: LazyLock<Shared<RecordKey, ParseBlob>> = LazyLock::new(Shared::new);
static SITE_FILES: LazyLock<Shared<FragmentKey, SiteFile>> = LazyLock::new(Shared::new);

/// Parses read from stored records.
pub(super) fn parses() -> &'static Shared<RecordKey, ParseBlob> {
    &PARSES
}

/// Method-call inputs computed from a stored parse and its stored resolution.
pub(super) fn site_files() -> &'static Shared<FragmentKey, SiteFile> {
    &SITE_FILES
}

/// A list with fewer entries than this is not swept.
const SWEEP_FLOOR: usize = 1024;

struct Slot<V> {
    value: Weak<V>,
    /// The value's bytes, its own allocation included.
    bytes: usize,
}

struct State<K, V> {
    slots: HashMap<K, Slot<V>>,
    /// How many slots the last sweep left.
    swept: usize,
}

/// Values some engine holds now, by the key of what they were computed from.
pub(super) struct Shared<K, V>(Mutex<State<K, V>>);

impl<K: Copy + Eq + Hash, V: HeapBytes> Shared<K, V> {
    fn new() -> Self {
        Self(Mutex::new(State {
            slots: HashMap::new(),
            swept: 0,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State<K, V>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The value listed under `key` while something holds it.
    pub(super) fn get(&self, key: K) -> Option<Arc<V>> {
        self.lock().slots.get(&key)?.value.upgrade()
    }

    /// Lists `value`, computed from what `key` names, and returns the value
    /// to keep: the one another engine listed meanwhile, if there is one.
    pub(super) fn keep(&self, key: K, value: Arc<V>) -> Arc<V> {
        let bytes = value.heap_bytes(&mut Seen::new());
        let mut state = self.lock();
        if let Some(listed) = state.slots.get(&key).and_then(|slot| slot.value.upgrade()) {
            return listed;
        }
        // A slot whose value is gone still holds the value's allocation, so
        // they are cleared before there are more of them than of the others.
        if state.slots.len() >= 2 * state.swept.max(SWEEP_FLOOR) {
            state.slots.retain(|_, slot| slot.value.strong_count() > 0);
            state.swept = state.slots.len();
            let room = 2 * state.swept.max(SWEEP_FLOOR);
            state.slots.shrink_to(room);
        }
        let slot = Slot {
            value: Arc::downgrade(&value),
            bytes,
        };
        state.slots.insert(key, slot);
        value
    }

    /// How many values are held, their bytes and the list's. `None` while
    /// another thread uses the list.
    fn memory(&self) -> Option<(usize, usize)> {
        let state = match self.0.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let table = hash_table_bytes(state.slots.capacity(), size_of::<(K, Slot<V>)>());
        let live = state
            .slots
            .values()
            .filter(|slot| slot.value.strong_count() > 0);
        Some(live.fold((0, table), |(files, bytes), slot| {
            (files + 1, bytes + slot.bytes)
        }))
    }
}

/// What the shared values take, for the memory census. Never waits.
pub(super) fn memory() -> MemoryEstimate {
    let (parses, sites) = (PARSES.memory(), SITE_FILES.memory());
    if parses.is_none() && sites.is_none() {
        return MemoryEstimate::busy();
    }
    let busy = parses.is_none() || sites.is_none();
    let (parses, parse_bytes) = parses.unwrap_or_default();
    let (sites, site_bytes) = sites.unwrap_or_default();
    let bytes = u64::try_from(parse_bytes + site_bytes).unwrap_or(u64::MAX);
    let memory = if busy {
        MemoryEstimate::partial(bytes).gap("files_busy")
    } else {
        MemoryEstimate::estimated(bytes)
    };
    memory
        .count("parses", parses)
        .count("parse_bytes", parse_bytes)
        .count("method_call_inputs", sites)
        .count("method_call_input_bytes", site_bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_value_is_shared_while_held_and_forgotten_after() {
        let shared = Shared::<u32, String>::new();
        assert!(shared.get(1).is_none());
        let first = shared.keep(1, Arc::new("one".to_string()));
        let other = shared.keep(1, Arc::new("one".to_string()));
        assert!(Arc::ptr_eq(&first, &other));
        assert!(Arc::ptr_eq(&first, &shared.get(1).unwrap()));
        assert_eq!(shared.memory().unwrap().0, 1);
        drop((first, other));
        assert!(shared.get(1).is_none());
        assert_eq!(shared.memory().unwrap().0, 0);

        // Values nobody holds don't pile up.
        let held = (0..100)
            .map(|key| shared.keep(key, Arc::new(key.to_string())))
            .collect::<Vec<_>>();
        for key in 100..100_000 {
            drop(shared.keep(key, Arc::new(key.to_string())));
        }
        assert!(shared.lock().slots.len() <= 2 * SWEEP_FLOOR);
        assert_eq!(shared.memory().unwrap().0, held.len());
        let busy = shared.lock();
        assert!(shared.memory().is_none(), "the census never waits");
        drop(busy);
    }
}

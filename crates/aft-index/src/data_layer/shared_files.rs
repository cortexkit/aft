//! What call-graph engines read of a file from the stored graph or work out
//! from it, held once for every engine of the process that needs the same
//! value.
//!
//! Most worktrees of a repository store the same facts about most files, and
//! an engine keeps what it computed from them for as long as it lives. The
//! first engine to compute a file's value lists it here under the key of the
//! stored bytes it was computed from; another that needs the value for the
//! same key takes that one instead of reading and computing it again. The
//! list holds nothing: a value goes with the last engine that keeps it.
//!
//! Three kinds of values are shared. Two are listed under a key that names
//! everything they depend on, so an engine finds one before it computes it:
//!
//! - a file's parse, under its record's key: the content, the language with
//!   its grammar's version, and the extractor's version;
//! - a file's method-call inputs, under its fragment's key: that record, the
//!   path, and the bytes of the file's resolution in this checkout. Checkouts
//!   that hold the same content but resolved it differently have different
//!   fragments, and don't share.
//!
//! The third is a file's bound surface: its symbols, exports and modules, with
//! the files those lead to in its checkout. An engine binds each file itself,
//! then lists the surface under a hash of its content and compares it with the
//! one already listed there. Only an equal one replaces it, so nothing has to
//! prove which other files a surface depends on.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, TryLockError, Weak};

use aft_store::content::RecordKey;
use aft_store::graph::FragmentKey;
use aft_store::heap::{hash_table_bytes, HeapBytes, Seen};

use super::callgraph::SiteFile;
use crate::callgraph_store::join::ParseBlob;
use crate::callgraph_store::DbFileIndex;
use crate::memory::MemoryEstimate;

static PARSES: LazyLock<Shared<RecordKey, ParseBlob>> = LazyLock::new(Shared::new);
static SITE_FILES: LazyLock<Shared<FragmentKey, SiteFile>> = LazyLock::new(Shared::new);

static SURFACES: LazyLock<Shared<u64, DbFileIndex>> = LazyLock::new(Shared::new);

/// Parses read from stored records.
pub(super) fn parses() -> &'static Shared<RecordKey, ParseBlob> {
    &PARSES
}

/// Method-call inputs computed from a stored parse and its stored resolution.
pub(super) fn site_files() -> &'static Shared<FragmentKey, SiteFile> {
    &SITE_FILES
}

/// The surface to keep for `surface`: an equal one that some engine holds, or
/// `surface` itself. Also whether the kept one is listed, and so counted once
/// for all its holders. `bytes` are its bytes, its own allocation included.
pub(super) fn keep_surface(surface: Arc<DbFileIndex>, bytes: usize) -> (Arc<DbFileIndex>, bool) {
    SURFACES.keep_equal(surface.fingerprint(), surface, bytes)
}

/// The bytes of every value some engine holds, each counted once. Waits for
/// the lists, each held for as long as a walk over it takes.
pub(super) fn held_bytes() -> u64 {
    let bytes = PARSES.bytes() + SITE_FILES.bytes() + SURFACES.bytes();
    u64::try_from(bytes).unwrap_or(u64::MAX)
}

/// Frees what is left of the values nobody holds any more. A listed value's
/// own allocation stays until then, only what it pointed to goes at once.
pub(super) fn sweep() {
    PARSES.lock().sweep();
    SITE_FILES.lock().sweep();
    SURFACES.lock().sweep();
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

impl<K: Eq + Hash, V> State<K, V> {
    fn sweep(&mut self) {
        self.slots.retain(|_, slot| slot.value.strong_count() > 0);
        self.swept = self.slots.len();
        self.slots.shrink_to(2 * self.swept.max(SWEEP_FLOOR));
    }

    /// How many values are held, and their bytes with the list's.
    fn held(&self) -> (usize, usize) {
        let table = hash_table_bytes(self.slots.capacity(), size_of::<(K, Slot<V>)>());
        let live = self
            .slots
            .values()
            .filter(|slot| slot.value.strong_count() > 0);
        live.fold((0, table), |(values, bytes), slot| {
            (values + 1, bytes + slot.bytes)
        })
    }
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
        self.list(key, value, bytes)
    }

    /// [`Self::keep`] for a value of `bytes`.
    fn list(&self, key: K, value: Arc<V>, bytes: usize) -> Arc<V> {
        let mut state = self.lock();
        if let Some(listed) = state.slots.get(&key).and_then(|slot| slot.value.upgrade()) {
            return listed;
        }
        // A slot whose value is gone still holds the value's allocation, so
        // they are cleared before there are more of them than of the others.
        if state.slots.len() >= 2 * state.swept.max(SWEEP_FLOOR) {
            state.sweep();
        }
        let slot = Slot {
            value: Arc::downgrade(&value),
            bytes,
        };
        state.slots.insert(key, slot);
        value
    }

    /// [`Self::keep`] for a `key` that different values can have: the listed
    /// value is taken only if it equals `value`. Also returns whether the
    /// value to keep is the listed one.
    fn keep_equal(&self, key: K, value: Arc<V>, bytes: usize) -> (Arc<V>, bool)
    where
        V: PartialEq,
    {
        let listed = self.list(key, Arc::clone(&value), bytes);
        if Arc::ptr_eq(&listed, &value) || *listed == *value {
            (listed, true)
        } else {
            (value, false)
        }
    }

    fn bytes(&self) -> usize {
        self.lock().held().1
    }

    /// How many values are held, their bytes and the list's. `None` while
    /// another thread uses the list.
    fn memory(&self) -> Option<(usize, usize)> {
        let state = match self.0.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        Some(state.held())
    }
}

/// What the shared values take, for the memory census. Never waits.
pub(super) fn memory() -> MemoryEstimate {
    let (parses, sites, surfaces) = (PARSES.memory(), SITE_FILES.memory(), SURFACES.memory());
    if parses.is_none() && sites.is_none() && surfaces.is_none() {
        return MemoryEstimate::busy();
    }
    let busy = parses.is_none() || sites.is_none() || surfaces.is_none();
    let (parses, parse_bytes) = parses.unwrap_or_default();
    let (sites, site_bytes) = sites.unwrap_or_default();
    let (surfaces, surface_bytes) = surfaces.unwrap_or_default();
    let bytes = u64::try_from(parse_bytes + site_bytes + surface_bytes).unwrap_or(u64::MAX);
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
        .count("surfaces", surfaces)
        .count("surface_bytes", surface_bytes)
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
        shared.lock().sweep();
        assert_eq!(shared.lock().slots.len(), held.len());
    }

    #[test]
    fn a_value_is_taken_for_another_only_if_it_is_equal() {
        let shared = Shared::<u32, String>::new();
        let keep = |text: &str| shared.keep_equal(1, Arc::new(text.to_string()), 100);
        let (first, listed) = keep("one");
        assert!(listed);
        let (equal, listed) = keep("one");
        assert!(listed && Arc::ptr_eq(&first, &equal));
        // Another value with the same key stays its engine's own.
        let (other, listed) = keep("two");
        assert_eq!((other.as_str(), listed), ("two", false));
        let table = shared.memory().unwrap().1 - 100;
        assert_eq!(shared.bytes(), table + 100, "held twice, counted once");
        drop((first, equal));
        assert_eq!(shared.bytes(), table);
        assert!(keep("two").1, "the key is free again");
    }
}

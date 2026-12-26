use std::borrow::Borrow;
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

/// A byte-accounted cache that evicts least recently used entries first.
/// Callers supply the charge for each entry, including any heap it owns.
#[derive(Debug)]
pub struct ByteLru<K, V> {
    entries: HashMap<K, Entry<V>>,
    by_use: BTreeMap<u64, K>,
    clock: u64,
    budget: usize,
    resident: usize,
    evictions: u64,
}

#[derive(Debug)]
struct Entry<V> {
    value: V,
    bytes: usize,
    used_at: u64,
}

impl<K: Clone + Eq + Hash, V> ByteLru<K, V> {
    pub fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            by_use: BTreeMap::new(),
            clock: 0,
            budget,
            resident: 0,
            evictions: 0,
        }
    }

    pub fn get<Q: Eq + Hash + ?Sized>(&mut self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        let entry = self.entries.get_mut(key)?;
        self.clock += 1;
        let old = std::mem::replace(&mut entry.used_at, self.clock);
        let key = self
            .by_use
            .remove(&old)
            .expect("cache entry has a use stamp");
        self.by_use.insert(self.clock, key);
        Some(&entry.value)
    }

    pub fn peek<Q: Eq + Hash + ?Sized>(&self, key: &Q) -> Option<&V>
    where
        K: Borrow<Q>,
    {
        self.entries.get(key).map(|entry| &entry.value)
    }

    /// Keep a new key after evicting enough to make room. A value larger
    /// than the entire budget is not kept and does not displace other values.
    pub fn insert(&mut self, key: K, value: V, bytes: usize, mut evicted: impl FnMut(K)) {
        debug_assert!(!self.entries.contains_key(&key));
        if bytes > self.budget {
            return;
        }
        while self.resident > self.budget - bytes {
            let (_, oldest) = self.by_use.pop_first().expect("charged entries exist");
            let entry = self
                .entries
                .remove(&oldest)
                .expect("use stamp names an entry");
            self.resident -= entry.bytes;
            self.evictions += 1;
            evicted(oldest);
        }
        self.clock += 1;
        self.resident += bytes;
        self.by_use.insert(self.clock, key.clone());
        self.entries.insert(
            key,
            Entry {
                value,
                bytes,
                used_at: self.clock,
            },
        );
    }

    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.entries.keys()
    }

    pub fn remove(&mut self, key: &K) {
        drop(self.remove_value(key));
    }

    /// Removes `key` and hands its value over, for a caller that frees it
    /// later.
    pub fn remove_value(&mut self, key: &K) -> Option<V> {
        let entry = self.entries.remove(key)?;
        self.by_use.remove(&entry.used_at);
        self.resident -= entry.bytes;
        Some(entry.value)
    }

    pub fn stats(&self) -> (usize, usize, u64) {
        (self.resident, self.entries.len(), self.evictions)
    }
}

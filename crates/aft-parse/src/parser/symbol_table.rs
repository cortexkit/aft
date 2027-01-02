//! The hash table behind [`SymbolCache`]: its size, and giving it back.

use super::SymbolCache;
use crate::memory::MemoryEstimate;

impl SymbolCache {
    /// Empties the cache and hands back what it held, table included.
    /// `HashMap::clear` would keep a table sized for every file the cache
    /// ever held. The caller chooses where to drop the result: freeing every
    /// entry of a large checkout takes a while.
    ///
    /// The generation advances, so a background writer that started before
    /// the reset cannot put its entries into the emptied cache.
    #[must_use = "drop the old entries where freeing them may take a while"]
    pub fn take_for_reset(&mut self) -> Self {
        let empty = Self {
            generation: self.generation.wrapping_add(1),
            stored: self.stored.clone(),
            ..Self::new()
        };
        std::mem::replace(self, empty)
    }

    /// Clears all entries, frees their table, and returns the new generation.
    pub fn reset(&mut self) -> u64 {
        drop(self.take_for_reset());
        self.generation
    }

    /// Lets the entries that a fill of generation `generation` loaded share
    /// what other checkouts' caches hold of the same files.
    pub fn settle_for_generation(&mut self, generation: u64) {
        if self.generation == generation {
            self.entries.settle();
        }
    }

    /// Estimate the resident hot symbol map from its table, the cached paths
    /// and the strings owned by each symbol. The names of files below the
    /// root and shared symbols are left out: the process counts them once.
    /// Tree-sitter parse trees are request-local and are therefore not part of
    /// this long-lived estimate.
    pub fn estimated_memory(&self) -> MemoryEstimate {
        self.memory_of(self.entries.totals())
    }

    /// The table is counted by its capacity: a cache that was emptied without
    /// a reset still holds it.
    fn memory_of(&self, (symbols, payload_bytes): (usize, u64)) -> MemoryEstimate {
        let table_bytes = self.table_bytes();
        let bytes = if table_bytes == 0 {
            0
        } else {
            payload_bytes.saturating_add(table_bytes)
        };
        MemoryEstimate::estimated(bytes)
            .count("entries", self.entries.len())
            .count("symbols", symbols)
            .count_u64("table_bytes", table_bytes)
    }

    /// The bytes of the entry table itself, occupied slots and free ones,
    /// without what the entries own elsewhere.
    pub fn table_bytes(&self) -> u64 {
        crate::memory::usize_to_u64(self.entries.table_bytes())
    }
}

/// What tests of other crates look at.
#[cfg(any(test, feature = "test-support"))]
impl SymbolCache {
    /// [`Self::estimated_memory`] from a walk over every entry instead of the
    /// running totals.
    pub fn recounted_memory_for_test(&self) -> MemoryEstimate {
        self.memory_of(self.entries.recounted_totals())
    }

    /// The names of the files below the root, in path order.
    pub fn names_for_test(&self) -> Vec<aft_store::names::PathName> {
        self.entries.names()
    }

    pub fn has_modules_for_test(&self, path: &std::path::Path) -> bool {
        self.cached(path)
            .is_some_and(|cached| cached.modules.is_some())
    }

    pub fn set_mtime_for_test(&mut self, path: &std::path::Path, mtime: std::time::SystemTime) {
        self.entries
            .update(path, |entry| entry.mtime = mtime.into())
            .expect("the file is cached");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_frees_the_table_and_refuses_older_writers() {
        let mut cache = SymbolCache::new();
        assert_eq!(cache.table_bytes(), 0);
        let root = std::env::temp_dir();
        cache.set_project_root(root.clone());
        let insert = |cache: &mut SymbolCache, generation, file: usize| {
            cache.insert_for_generation(
                generation,
                root.join(format!("src/file_{file}.rs")),
                std::time::SystemTime::UNIX_EPOCH,
                file as u64,
                blake3::hash(&file.to_le_bytes()),
                Vec::new(),
            )
        };
        let before = cache.generation();
        for file in 0..10_000 {
            assert!(insert(&mut cache, before, file));
        }
        let held = cache.table_bytes();
        assert!(held > 500_000, "{held} bytes");

        let after = cache.reset();
        assert_ne!(after, before);
        assert_eq!((cache.len(), cache.table_bytes()), (0, 0));
        assert_eq!(cache.estimated_memory().estimated_bytes, Some(0));

        assert!(!insert(&mut cache, before, 1), "a stale writer was let in");
        assert!(insert(&mut cache, after, 1));
        assert_eq!(cache.len(), 1);

        // Removing the last entry keeps the table, and the estimate says so.
        cache.invalidate(&root.join("src/file_1.rs"));
        let memory = cache.estimated_memory();
        assert_eq!(memory.counts["entries"], 0);
        assert_eq!(memory.estimated_bytes, Some(cache.table_bytes()));
        assert_eq!(memory.counts["table_bytes"], cache.table_bytes());
        assert!(cache.table_bytes() > 0);
    }
}

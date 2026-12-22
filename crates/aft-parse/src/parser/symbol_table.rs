//! The hash table behind [`SymbolCache`]: its size, and giving it back.

use std::path::PathBuf;

use aft_store::heap::hash_table_bytes;

use super::{CachedSymbols, SymbolCache};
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
            ..Self::new()
        };
        std::mem::replace(self, empty)
    }

    /// Clears all entries, frees their table, and returns the new generation.
    pub fn reset(&mut self) -> u64 {
        drop(self.take_for_reset());
        self.generation
    }

    /// Estimate the resident hot symbol map from its table, the cached paths
    /// and the strings owned by each symbol. Tree-sitter parse trees are
    /// request-local and are therefore not part of this long-lived estimate.
    pub fn estimated_memory(&self) -> MemoryEstimate {
        let root_bytes = self
            .project_root
            .as_deref()
            .map_or(0, crate::memory::path_bytes);
        self.memory_of(
            self.entry_bytes.saturating_add(root_bytes),
            self.symbol_count,
        )
    }

    /// The table is counted by its capacity: a cache that was emptied without
    /// a reset still holds it.
    pub(super) fn memory_of(&self, payload_bytes: u64, symbols: usize) -> MemoryEstimate {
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
        crate::memory::usize_to_u64(hash_table_bytes(
            self.entries.capacity(),
            std::mem::size_of::<(PathBuf, CachedSymbols)>(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_frees_the_table_and_refuses_older_writers() {
        let mut cache = SymbolCache::new();
        assert_eq!(cache.table_bytes(), 0);
        cache.set_project_root(std::env::temp_dir());
        let insert = |cache: &mut SymbolCache, generation, file: usize| {
            cache.insert_for_generation(
                generation,
                PathBuf::from(format!("src/file_{file}.rs")),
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
        assert!(held > 1_000_000, "{held} bytes");

        let after = cache.reset();
        assert_ne!(after, before);
        assert_eq!((cache.len(), cache.table_bytes()), (0, 0));
        assert_eq!(cache.estimated_memory().estimated_bytes, Some(0));

        assert!(!insert(&mut cache, before, 1), "a stale writer was let in");
        assert!(insert(&mut cache, after, 1));
        assert_eq!(cache.len(), 1);

        // Removing the last entry keeps the table, and the estimate says so.
        cache.invalidate(std::path::Path::new("src/file_1.rs"));
        let memory = cache.estimated_memory();
        assert_eq!(memory.counts["entries"], 0);
        assert_eq!(memory.estimated_bytes, Some(cache.table_bytes()));
        assert_eq!(memory.counts["table_bytes"], cache.table_bytes());
        assert!(cache.table_bytes() > 0);
    }
}

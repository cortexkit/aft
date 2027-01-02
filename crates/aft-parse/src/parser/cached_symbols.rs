//! Reads of the shared symbol cache that never parse, insert or refresh an
//! entry. How full the cache is decides which ranking a search uses, so a
//! caller that only displays symbols must leave it as it was.

use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use super::{fresh_file_stamp, ParsedFile, SharedSymbolCache, SymbolCache};
use crate::symbols::Symbol;

/// Reads published symbols without putting them in a checkout's private cache.
pub trait StoredSymbolSource: Send + Sync {
    fn symbols(&self, path: &Path) -> Option<Arc<Vec<Symbol>>>;
    fn snapshot_symbols(&self, path: &Path, snapshot: &ParsedFile) -> Option<Arc<Vec<Symbol>>>;
    fn symbol_count(&self, path: &Path) -> Option<usize>;
}

impl SymbolCache {
    /// The source must not keep the checkout alive after it is unbound.
    pub fn set_stored_source(&mut self, source: Option<Arc<dyn StoredSymbolSource>>) {
        self.stored = source;
    }
}

pub(super) fn stored_source(cache: &SharedSymbolCache) -> Option<Arc<dyn StoredSymbolSource>> {
    cache.read().ok()?.stored.clone()
}

/// The symbol table `cache` holds for `path`, shared rather than copied, when
/// it still describes the file on disk. `None` means the caller must parse.
pub fn fresh_cached_symbols(cache: &SharedSymbolCache, path: &Path) -> Option<Arc<Vec<Symbol>>> {
    // The freshness check may hash the file, so the guard is released first.
    let cached = cache.read().ok()?.cached(path)?;
    fresh_file_stamp(path, cached.stamp, cached.size, cached.content_hash)?;
    Some(cached.symbols)
}

pub fn cached_symbol_count_shared(
    cache: &SharedSymbolCache,
    path: &Path,
    _mtime: SystemTime,
    size: u64,
) -> Option<usize> {
    let cached = cache.read().ok()?.cached(path)?;
    if cached.size != size {
        return None;
    }
    fresh_file_stamp(path, cached.stamp, cached.size, cached.content_hash)?;
    // Hashing runs without a guard. A replacement during that I/O must not
    // turn the old table into a fresh count for the newly installed entry.
    let current = cache.read().ok()?;
    current
        .entries
        .get(path)
        .filter(|entry| entry.content.points_to(&cached.symbols))
        .map(|_| cached.symbols.len())
}

pub fn stored_symbol_count_shared(cache: &SharedSymbolCache, path: &Path) -> Option<usize> {
    stored_source(cache)?.symbol_count(path)
}

#[cfg(test)]
mod tests {
    use std::sync::RwLock;

    use super::super::{content_hash_for_source, ContentSymbols, FileParser, SymbolCache};
    use super::*;

    #[test]
    fn a_read_shares_the_fresh_table_and_leaves_the_cache_as_it_was() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lib.rs");
        let source = "pub fn first() {}\n";
        std::fs::write(&path, source).unwrap();
        let symbols = Arc::new(FileParser::new().extract_symbols(&path).unwrap());
        let cache: SharedSymbolCache = Arc::new(RwLock::new(SymbolCache::new()));
        let shape = |cache: &SharedSymbolCache| cache.read().unwrap().memory_shape();

        let empty = shape(&cache);
        assert!(fresh_cached_symbols(&cache, &path).is_none());
        assert_eq!(shape(&cache), empty, "a miss inserts nothing");

        cache.write().unwrap().insert_shared_table(
            &path,
            SystemTime::UNIX_EPOCH,
            ContentSymbols::shared(
                Arc::clone(&symbols),
                source.len() as u64,
                content_hash_for_source(source),
            ),
        );
        let filled = shape(&cache);
        let read = fresh_cached_symbols(&cache, &path).expect("the file is unchanged");
        assert!(Arc::ptr_eq(&read, &symbols), "no symbol is copied");

        // Same length, other bytes: only the content tells them apart.
        std::fs::write(&path, "pub fn other() {}\n").unwrap();
        assert!(fresh_cached_symbols(&cache, &path).is_none());
        std::fs::remove_file(&path).unwrap();
        assert!(fresh_cached_symbols(&cache, &path).is_none());
        assert_eq!(shape(&cache), filled);
    }
}

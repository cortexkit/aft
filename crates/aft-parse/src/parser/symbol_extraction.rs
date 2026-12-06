use super::*;

impl FileParser {
    /// Extract symbols from a file using language-specific query patterns.
    /// Unchanged files reuse the cached table without re-parsing.
    pub fn extract_symbols(&mut self, path: &Path) -> Result<Vec<Symbol>, AftError> {
        self.extract_symbols_with_cache_status(path)
            .map(|(symbols, _)| symbols)
    }

    pub fn extract_symbols_with_cache_status(
        &mut self,
        path: &Path,
    ) -> Result<(Vec<Symbol>, bool), AftError> {
        let (symbols, changed, hit) = self.extract_symbols_shared_inner(path, read_source)?;
        #[cfg(any(test, feature = "test-support"))]
        if hit {
            work_counters::CACHED_SYMBOL_COPIES.with(|count| count.set(count.get() + 1));
        }
        let _ = hit;
        #[cfg(any(test, feature = "test-support"))]
        if Arc::strong_count(&symbols) > 1 {
            work_counters::OWNED_SYMBOL_COPIES.with(|count| count.set(count.get() + 1));
        }
        Ok((Arc::unwrap_or_clone(symbols), changed))
    }

    /// Borrow the immutable cached table without copying every symbol string.
    pub fn extract_symbols_shared(&mut self, path: &Path) -> Result<Arc<Vec<Symbol>>, AftError> {
        self.extract_symbols_shared_with_reader(path, read_source)
    }

    /// Use the normal outline extractor and symbol cache, but let a scanner
    /// apply its own source admission rules and size limit before parsing.
    pub fn extract_symbols_shared_with_reader(
        &mut self,
        path: &Path,
        read: impl Fn(&Path) -> std::io::Result<String>,
    ) -> Result<Arc<Vec<Symbol>>, AftError> {
        self.extract_symbols_shared_inner(path, read)
            .map(|(symbols, _, _)| symbols)
    }
}

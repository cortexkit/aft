use std::path::Path;
use std::sync::Arc;

use super::{
    cache_freshness, navigation_symbols, stored_source, ContentSymbols, Extra, FileParser,
};
use super::{AftError, ParsedFile, Symbol};

impl ParsedFile {
    /// The parser hash of the captured source, or the capped sentinel.
    pub fn content_hash(&self) -> blake3::Hash {
        self.content_hash
    }
}

impl FileParser {
    /// Reuse a validated request snapshot rather than reopening its source.
    pub fn extract_symbols_from_snapshot(
        &mut self,
        path: &Path,
        parsed: &ParsedFile,
    ) -> Result<Arc<Vec<Symbol>>, AftError> {
        let cached = self
            .symbol_cache
            .read()
            .map_err(|_| poisoned())?
            .cached(path);
        let stored = stored_source(&self.symbol_cache);
        let (symbols, borrowed) = match cached {
            Some(cached)
                if cached.size == parsed.size
                    && cached.content_hash == parsed.content_hash
                    && (parsed.content_hash != cache_freshness::zero_hash()
                        || parsed.stamp.is_some() && cached.stamp == parsed.stamp) =>
            {
                (cached.symbols, cached.borrowed)
            }
            _ => match stored.and_then(|source| source.snapshot_symbols(path, parsed)) {
                Some(symbols) => (symbols, true),
                None => (
                    Arc::new(navigation_symbols::extract(
                        &parsed.source,
                        &parsed.tree,
                        parsed.lang,
                    )?),
                    false,
                ),
            },
        };
        let mut cache = self.symbol_cache.write().map_err(|_| poisoned())?;
        if self
            .symbol_cache_generation
            .is_none_or(|generation| generation == cache.generation)
        {
            let content = if borrowed {
                ContentSymbols::borrowed(&symbols, parsed.size, parsed.content_hash)
            } else {
                ContentSymbols::private(Arc::clone(&symbols), parsed.size, parsed.content_hash)
            };
            let extra = Extra {
                stamp: parsed.stamp,
                modules: parsed.modules.clone(),
                outline_facts: None,
            };
            let has_error = Some(parsed.tree.root_node().has_error());
            cache.insert_entry(path, parsed.mtime, content, has_error, extra);
        }
        Ok(symbols)
    }
}

fn poisoned() -> AftError {
    AftError::ParseError {
        message: "symbol cache lock poisoned".into(),
    }
}

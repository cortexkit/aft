//! Bounds on cold syntax work done by a search, not on indexing or navigation.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{request_files, waits};
use crate::symbols::Symbol;

// Keep ordinary source files eligible, even if a cold parse takes longer
// than the budget for adding names to several rows. Generated files tens of
// megabytes long can take seconds per parse.
pub(super) const MAX_SOURCE_BYTES: u64 = 1024 * 1024;
const TOTAL_PREVIEW_PARSE: Duration = Duration::from_millis(150);
const PREVIEW_CACHE_BYTES: usize = 4 * 1024 * 1024;
const PREVIEW_CACHE_FILES: usize = 64;

/// Source code that exact search may still have read, because
/// `search_index_max_file_size` allows it, but that is too large to parse here.
pub(super) fn is_source_too_large(path: &Path) -> bool {
    super::exact_lane::is_definition_source(path)
        && crate::bounded_io::metadata(path).is_ok_and(|file| file.len() > MAX_SOURCE_BYTES)
}

/// A checked file snapshot suitable for search-time syntax work. The length
/// check at open also covers files that grew since a prior observation.
pub(super) fn read_parse_source(path: &Path) -> Option<Arc<request_files::RequestFile>> {
    let request = request_files::current();
    let read = waits::timed(waits::SearchWait::FileRead, || {
        request_files::read_through(request.as_deref(), path, |path| {
            if crate::bounded_io::metadata(path)?.len() > MAX_SOURCE_BYTES {
                return Err(std::io::Error::other(
                    "source too large for search syntax work",
                ));
            }
            let mut reader = crate::bounded_io::reader(path, None)?;
            let size = reader.size_at_open();
            if size > MAX_SOURCE_BYTES {
                return Err(std::io::Error::other(
                    "source too large for search syntax work",
                ));
            }
            crate::large_read::allow_whole(crate::large_read::Site::SourceFile, path, size)?;
            let bytes = reader.append(Vec::new(), size as usize)?;
            crate::large_read::record_whole(crate::large_read::Site::SourceFile, bytes.len());
            Ok((bytes, None))
        })
    })
    .ok()?;
    (read.file.bytes().len() as u64 <= MAX_SOURCE_BYTES).then_some(read.file)
}

pub(super) struct PreviewParses {
    remaining: Duration,
    attempted: bool,
}

impl Default for PreviewParses {
    fn default() -> Self {
        Self {
            remaining: TOTAL_PREVIEW_PARSE,
            attempted: false,
        }
    }
}

impl PreviewParses {
    pub(super) fn symbols(&mut self, path: &Path) -> Option<Arc<Vec<Symbol>>> {
        let lang = crate::parser::language_for_extension(path).or_else(|| {
            crate::parser::dynamic_language_for_extension(path, cfg!(feature = "wasm-grammars"))
        })?;
        if self.attempted && self.remaining.is_zero() && !CACHE.lock().ok()?.has_path(path) {
            return None;
        }
        let file = read_parse_source(path)?;
        let source = file.utf8()?;
        let digest = file.digest();
        if let Some(symbols) = CACHE.lock().ok()?.get(path, digest) {
            return Some(symbols);
        }
        if self.attempted && self.remaining.is_zero() {
            return None;
        }
        let started = Instant::now();
        let parse =
            || crate::parser::FileParser::symbols_from_preview_source(path, source, lang).ok();
        let symbols = waits::timed(waits::SearchWait::Parse, || {
            if self.attempted {
                aft_base::work_deadline::run(started + self.remaining, parse)
                    .ok()
                    .flatten()
            } else {
                // A page with a single cold result still gets its name even
                // when parsing that file alone takes more than the budget.
                parse()
            }
        });
        self.attempted = true;
        self.remaining = self.remaining.saturating_sub(started.elapsed());
        let mut symbols = symbols?;
        for symbol in &mut symbols {
            // The preview uses only the name, range, kind and export flag.
            symbol.signature = None;
            symbol.parent = None;
            symbol.scope_chain = Vec::new();
        }
        let symbols = Arc::new(symbols);
        if let Ok(mut cache) = CACHE.lock() {
            cache.keep(path, digest, &symbols);
        }
        Some(symbols)
    }
}

struct CachedPreview {
    path: PathBuf,
    digest: blake3::Hash,
    symbols: Arc<Vec<Symbol>>,
    bytes: usize,
}

struct PreviewCache {
    entries: VecDeque<CachedPreview>,
    bytes: usize,
}

// Rendering must not warm the index whose readiness selects ranking methods.
// Cache only previews, and key them by the bytes just read, not mtime.
static CACHE: Mutex<PreviewCache> = Mutex::new(PreviewCache {
    entries: VecDeque::new(),
    bytes: 0,
});

impl PreviewCache {
    fn has_path(&self, path: &Path) -> bool {
        self.entries.iter().any(|entry| entry.path == path)
    }

    fn get(&mut self, path: &Path, digest: blake3::Hash) -> Option<Arc<Vec<Symbol>>> {
        let i = self
            .entries
            .iter()
            .position(|entry| entry.path == path && entry.digest == digest)?;
        let entry = self.entries.remove(i)?;
        let symbols = Arc::clone(&entry.symbols);
        self.entries.push_back(entry);
        Some(symbols)
    }

    fn keep(&mut self, path: &Path, digest: blake3::Hash, symbols: &Arc<Vec<Symbol>>) {
        let bytes = std::mem::size_of::<CachedPreview>()
            + path.as_os_str().len()
            + symbols.capacity() * std::mem::size_of::<Symbol>()
            + symbols
                .iter()
                .map(|symbol| symbol.name.capacity())
                .sum::<usize>();
        if bytes > PREVIEW_CACHE_BYTES || self.get(path, digest).is_some() {
            return;
        }
        while self.bytes + bytes > PREVIEW_CACHE_BYTES || self.entries.len() >= PREVIEW_CACHE_FILES
        {
            let removed = self
                .entries
                .pop_front()
                .expect("only a nonempty cache can be full");
            self.bytes -= removed.bytes;
        }
        self.entries.push_back(CachedPreview {
            path: path.to_path_buf(),
            digest,
            symbols: Arc::clone(symbols),
            bytes,
        });
        self.bytes += bytes;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_reads_once_preview_does_not_parse_a_source_above_the_limit() {
        let project = tempfile::tempdir().unwrap();
        let path = project.path().join("oversized.rs");
        let source = format!(
            "fn found() {{}}\n/*{}*/",
            " ".repeat(MAX_SOURCE_BYTES as usize)
        );
        std::fs::write(&path, source).unwrap();
        let timings = waits::begin();
        assert!(PreviewParses::default().symbols(&path).is_none());
        assert_eq!(
            timings
                .finish()
                .unwrap()
                .slot(waits::SearchWait::Parse)
                .count,
            0
        );
    }

    #[test]
    fn search_reads_once_preview_budget_stops_cold_parses_but_keeps_warm_symbols() {
        let project = tempfile::tempdir().unwrap();
        let first = project.path().join("first.rs");
        let second = project.path().join("second.rs");
        std::fs::write(&first, "fn first() {}\n").unwrap();
        std::fs::write(&second, "fn second() {}\n").unwrap();
        let mut budget = PreviewParses {
            remaining: Duration::ZERO,
            attempted: false,
        };
        let timings = waits::begin();
        // The first cold parse runs even if no time is left in the budget.
        assert_eq!(budget.symbols(&first).unwrap()[0].name, "first");
        assert!(budget.symbols(&second).is_none());
        assert_eq!(budget.symbols(&first).unwrap()[0].name, "first");
        std::fs::write(&first, "fn edited() {}\n").unwrap();
        assert!(budget.symbols(&first).is_none());
        assert_eq!(
            timings
                .finish()
                .unwrap()
                .slot(waits::SearchWait::Parse)
                .count,
            1
        );
    }
}

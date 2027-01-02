//! Outline's symbols from the data layer.
//!
//! Outline, zoom and `trace_data` read a file's symbols through the
//! provider's shared symbol cache, which parses the file on a miss. When the
//! data layer runs, the content record of every parsed file also holds the
//! parser's symbol table for it, so the cache is filled from records instead
//! of parsing: for the whole checkout once a configure binds the root
//! ([`root_bound`]), and for `trace_data`'s own file before it looks a
//! symbol up ([`warm_file`]). A record is used only while the file on disk
//! still holds the content it was extracted from; any other file is left to
//! the ordinary parse on first use.
//!
//! A table taken from a record is shared with every other checkout of the
//! process ([`tables`]), so a worktree whose files match a sibling's takes
//! the sibling's tables instead of decoding the same records again. When
//! the checkout's recorded stat evidence still proves a file's content, by
//! the rule the store's own binds trust, the file is not read either.

mod symbol_source;
#[doc(hidden)]
pub mod tables;

#[doc(hidden)]
pub use symbol_source::{bind_symbol_source, symbols_published};

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use aft_store::content::OutlineSymbol;
use aft_store::ids::ContentKey;

use super::checkout::{CheckoutView, DataError};
use crate::parser::{ContentSymbols, SharedSymbolCache};
use crate::symbols::Symbol;

/// One file's outline as its stored content record holds it.
#[doc(hidden)]
pub struct StoredOutline {
    /// The content the symbols were extracted from.
    #[doc(hidden)]
    pub content: ContentKey,
    #[doc(hidden)]
    pub symbols: Vec<OutlineSymbol>,
}

/// What one prewarm did with the checkout's files.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[doc(hidden)]
pub struct Prewarm {
    /// Already in the cache for the file's current modification time.
    #[doc(hidden)]
    pub cached: u64,
    /// Filled from their records.
    #[doc(hidden)]
    pub loaded: u64,
    /// Left for an ordinary parse: changed since the publication or on disk,
    /// unreadable, or with no outline in their record.
    #[doc(hidden)]
    pub left: u64,
    /// The prewarm stopped before it visited every file.
    #[doc(hidden)]
    pub stopped: bool,
}

/// What became of one file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outcome {
    Cached,
    Loaded,
    Left,
    /// The cache was reset to another generation: nothing more is kept.
    Superseded,
}

/// Fills `cache`, while it is at `generation`, with the symbols of every
/// file of `view` whose record holds them and whose bytes on disk are still
/// the ones the record was extracted from. `stop` is asked between files.
///
/// # Errors
///
/// When a record cannot be read.
#[doc(hidden)]
pub fn prewarm(
    view: &CheckoutView,
    cache: &SharedSymbolCache,
    generation: u64,
    stop: &dyn Fn() -> bool,
) -> Result<Prewarm, DataError> {
    let _alloc_label =
        crate::alloc_trace::scope(crate::alloc_trace::Label::SYMBOL_PREWARM, Some(view.root()));
    let root = view.root().to_path_buf();
    if let Ok(mut cache) = cache.write() {
        if !cache.set_project_root_for_generation(generation, root.clone()) {
            return Ok(Prewarm {
                stopped: true,
                ..Prewarm::default()
            });
        }
    }
    let mut report = Prewarm::default();
    for record in view.current_state().paths() {
        if !super::content::is_parsed_language(&record.language) {
            continue;
        }
        if stop() {
            report.stopped = true;
            break;
        }
        let Some(path) = absolute(&root, &record.path) else {
            report.left += 1;
            continue;
        };
        match load(view, &record.path, &path, cache, generation)? {
            Outcome::Cached => report.cached += 1,
            Outcome::Loaded => report.loaded += 1,
            Outcome::Left => report.left += 1,
            Outcome::Superseded => {
                report.stopped = true;
                break;
            }
        }
    }
    if let Ok(mut cache) = cache.write() {
        cache.settle_for_generation(generation);
    }
    Ok(report)
}

/// Fills `cache` with the symbols of `file` (absolute, or relative to the
/// root) from its record in `view`, unless the cache holds them already.
/// Returns whether the cache now holds them for the file as it is on disk.
/// A file whose record cannot serve is left to the ordinary parse.
#[doc(hidden)]
pub fn warm_file(view: &CheckoutView, cache: &SharedSymbolCache, file: &Path) -> bool {
    let Some((relative, path)) = member(view, file) else {
        return false;
    };
    let Ok(generation) = cache.read().map(|cache| cache.generation()) else {
        return false;
    };
    matches!(
        load(view, &relative, &path, cache, generation),
        Ok(Outcome::Cached | Outcome::Loaded)
    )
}

/// The symbols of `file` (absolute, or relative to the root) as its record in
/// `view` holds them, when the file on disk still has that content. No symbol
/// cache is read or filled: how full a cache is decides how a search ranks, so
/// a reader that only shows symbols must not change it. `None` leaves the file
/// to the ordinary parse.
#[doc(hidden)]
pub fn stored_symbols(view: &CheckoutView, file: &Path) -> Option<Arc<Vec<Symbol>>> {
    let (relative, path) = member(view, file)?;
    // A parse goes by the name it is given, and a link can have another
    // extension than its target.
    if path.file_name() != file.file_name() {
        return None;
    }
    let table = stored_table(view, &relative, &path).ok()??;
    table.symbols()
}

fn snapshot_symbols(
    view: &CheckoutView,
    file: &Path,
    snapshot: &crate::parser::ParsedFile,
) -> Option<Arc<Vec<Symbol>>> {
    let (relative, path) = member(view, file)?;
    let record = view.unchanged_record(&relative)?;
    if path.file_name() != file.file_name() || !parsed_as(&path, &record.language) {
        return None;
    }
    let (size, hash, content) = source_facts(&snapshot.source, snapshot.content_hash());
    if content != record.content {
        return None;
    }
    verified_table(view, &relative, record, size, hash)
        .ok()??
        .symbols()
}

/// A fresh count from the publication, without keeping the file's table hot.
pub fn stored_symbol_count(view: &CheckoutView, file: &Path) -> Option<usize> {
    let (relative, path) = member(view, file)?;
    let record = view.unchanged_record(&relative)?;
    if path.file_name() != file.file_name() || !parsed_as(&path, &record.language) {
        return None;
    }
    if !stat_proves_content(&path, record) {
        let (_, _, content) = source_key(&path)?;
        if content != record.content {
            return None;
        }
    }
    let key = super::content::record_key(record.content, &record.language);
    tables::shared()
        .count(key)
        .or_else(|| view.outline_count(&relative).ok().flatten())
}

/// The name of `file` in `view`, relative to the root with `/` separators, and
/// its resolved location.
fn member(view: &CheckoutView, file: &Path) -> Option<(Vec<u8>, PathBuf)> {
    let canonical =
        |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let root = canonical(view.root());
    let path = canonical(&if file.is_relative() {
        view.root().join(file)
    } else {
        file.to_path_buf()
    });
    let relative = aft_store::scan::path_bytes(path.strip_prefix(&root).ok()?).ok()?;
    Some((relative, path))
}

/// The absolute path of `relative`, a `/`-separated path under `root`,
/// spelled with the platform's separators as the symbol cache's keys are.
fn absolute(root: &Path, relative: &[u8]) -> Option<PathBuf> {
    Some(root.join(super::vectors::native_path(relative)?))
}

/// Loads the symbols of the file at `relative` (absolute `path`) into
/// `cache` at `generation`, as a parse would have stored them: under the
/// modification time seen before reading, with the bytes' size and hash.
fn load(
    view: &CheckoutView,
    relative: &[u8],
    path: &Path,
    cache: &SharedSymbolCache,
    generation: u64,
) -> Result<Outcome, DataError> {
    let Ok(metadata) = crate::bounded_io::metadata(path) else {
        return Ok(Outcome::Left);
    };
    let Ok(modified) = metadata.modified() else {
        return Ok(Outcome::Left);
    };
    match cache.read() {
        Ok(cache) if cache.generation() == generation => {
            if cache.contains_path_with_mtime(path, modified) {
                return Ok(Outcome::Cached);
            }
        }
        _ => return Ok(Outcome::Superseded),
    }
    Ok(match stored_table(view, relative, path)? {
        Some(table) => insert(cache, generation, path, modified, table),
        None => Outcome::Left,
    })
}

/// The symbol table of the file at `relative` (absolute `path`) in `view`,
/// while the file on disk still has the content of its record. It comes from
/// the process's shared tables when some checkout took it from the same record
/// before, and from the record otherwise. `None` when neither can serve.
fn stored_table(
    view: &CheckoutView,
    relative: &[u8],
    path: &Path,
) -> Result<Option<Arc<ContentSymbols>>, DataError> {
    let Some(record) = view.unchanged_record(relative) else {
        return Ok(None);
    };
    if !parsed_as(path, &record.language) {
        return Ok(None);
    }
    let key = crate::data_layer::content::record_key(record.content, &record.language);
    // The checkout's stat evidence proves the file still holds the bytes
    // its record was read from: a shared table needs no read of the file.
    if stat_proves_content(path, record) {
        if let Some(table) = tables::shared().get(key) {
            return Ok(Some(table));
        }
    }
    // A parse reads the file as UTF-8 text and fails otherwise, so a file
    // that is not text is left to fail the same way.
    let Some((size, content_hash, content)) = source_key(path) else {
        return Ok(None);
    };
    if content != record.content {
        return Ok(None);
    }
    verified_table(view, relative, record, size, content_hash)
}

fn verified_table(
    view: &CheckoutView,
    relative: &[u8],
    record: &aft_store::checkout::PathRecord,
    size: u64,
    content_hash: blake3::Hash,
) -> Result<Option<Arc<ContentSymbols>>, DataError> {
    let key = super::content::record_key(record.content, &record.language);
    if let Some(table) = tables::shared().get(key) {
        return Ok(Some(table));
    }
    let Some(stored) = view.outline_symbols(relative)? else {
        return Ok(None);
    };
    let Some(symbols) = stored
        .symbols
        .iter()
        .map(super::content::symbol_from_outline)
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(None);
    };
    Ok(Some(tables::shared().share(
        key,
        symbols,
        size,
        content_hash,
    )))
}

fn stat_proves_content(path: &Path, record: &aft_store::checkout::PathRecord) -> bool {
    record.kind.has_content()
        && aft_store::stat::observe(path)
            .ok()
            .flatten()
            .is_some_and(|now| record.stat.proves_unchanged(&now))
}

fn source_key(path: &Path) -> Option<(u64, blake3::Hash, ContentKey)> {
    let source = crate::parser::read_source(path).ok()?;
    let hash = crate::parser::content_hash_for_source(&source);
    Some(source_facts(&source, hash))
}

fn source_facts(source: &str, hash: blake3::Hash) -> (u64, blake3::Hash, ContentKey) {
    let size = source.len() as u64;
    // The cache's content hash is capped; a content key always hashes all bytes.
    let content = if size > crate::cache_freshness::CONTENT_HASH_SIZE_CAP {
        ContentKey::of(source.as_bytes())
    } else {
        ContentKey::from_digest(aft_store::ids::Digest128::from_hash(&hash))
    };
    (size, hash, content)
}

/// Inserts a file's table into `cache` while it is at `generation`.
fn insert(
    cache: &SharedSymbolCache,
    generation: u64,
    path: &Path,
    modified: SystemTime,
    table: Arc<ContentSymbols>,
) -> Outcome {
    let Ok(mut cache) = cache.write() else {
        return Outcome::Superseded;
    };
    if cache.generation() != generation {
        return Outcome::Superseded;
    }
    cache.insert_shared_table(path, modified, table);
    Outcome::Loaded
}

#[cfg(any(test, all(unix, feature = "test-support")))]
thread_local! {
    /// Content records read for their outline on this thread.
    static RECORD_READS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts a content record read for its outline, for tests.
#[cfg(any(test, all(unix, feature = "test-support")))]
pub(crate) fn note_record_read() {
    RECORD_READS.with(|reads| reads.set(reads.get() + 1));
}

#[cfg(all(any(test, feature = "test-support"), unix))]
#[doc(hidden)]
pub fn record_reads() -> u64 {
    RECORD_READS.with(std::cell::Cell::get)
}

/// Whether a parse of `path` would use `language`, the one its record was
/// extracted as. Both choose by the same rules; this guards against them
/// drifting apart. A `.h` header's language comes from parsing its bytes,
/// so any of the languages it can resolve to is accepted.
fn parsed_as(path: &Path, language: &str) -> bool {
    if path.extension().is_some_and(|extension| extension == "h") {
        return matches!(language, "c" | "cpp" | "objc");
    }
    crate::parser::language_for_extension(path)
        .or_else(|| crate::parser::detect_language_any(path, cfg!(feature = "wasm-grammars")))
        .is_some_and(|lang| format!("{lang:?}").to_lowercase() == language)
}

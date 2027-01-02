//! The entries of a [`SymbolCache`](super::SymbolCache), in few bytes each.
//!
//! Every open checkout keeps an entry for each of its parsed files, so what
//! many entries have in common is held once: the root's path, the file's
//! path below it ([`PathName`]), and the content's symbols with its size and
//! hash ([`ContentSymbols`]). What only files that were outlined or parsed
//! here have is allocated for those alone ([`Extra`]).

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Component, Path, PathBuf, MAIN_SEPARATOR};
use std::sync::{Arc, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use aft_store::heap::{hash_table_bytes, COUNTS};
use aft_store::names::PathName;

use super::freshness::Stamp;
use super::{module_bytes, outline_facts::OutlineParseFacts, symbols_estimated_bytes, RustModule};
use crate::memory::{path_bytes, usize_to_u64};
use crate::symbols::Symbol;

pub mod settled;
use settled::SettledSymbols;

/// The symbols of one file content, with what tells whether a file on disk
/// still has that content.
pub struct ContentSymbols {
    /// Shared so a lookup can take the symbols under the cache's read lock
    /// with a reference-count bump, and copy them only after the lock is
    /// released and only if the entry turns out to be fresh.
    symbols: SymbolPayload,
    pub size: u64,
    pub content_hash: blake3::Hash,
    /// The process counts this once where every checkout's cache finds it
    /// (see [`Self::shared`]); a cache leaves it out of its own estimate.
    shared: bool,
}

enum SymbolPayload {
    Owned(Arc<Vec<Symbol>>),
    Borrowed(Weak<Vec<Symbol>>, usize),
}

impl ContentSymbols {
    /// Symbols that other checkouts' caches may hold too. The caller keeps
    /// them listed where the process counts their memory once, for as long as
    /// any cache holds them.
    pub fn shared(symbols: Arc<Vec<Symbol>>, size: u64, content_hash: blake3::Hash) -> Arc<Self> {
        Arc::new(Self {
            symbols: SymbolPayload::Owned(symbols),
            size,
            content_hash,
            shared: true,
        })
    }

    /// Symbols one cache holds and counts.
    pub fn private(symbols: Arc<Vec<Symbol>>, size: u64, content_hash: blake3::Hash) -> Arc<Self> {
        Arc::new(Self {
            symbols: SymbolPayload::Owned(symbols),
            size,
            content_hash,
            shared: false,
        })
    }

    pub(super) fn borrowed(
        symbols: &Arc<Vec<Symbol>>,
        size: u64,
        content_hash: blake3::Hash,
    ) -> Arc<Self> {
        Arc::new(Self {
            symbols: SymbolPayload::Borrowed(Arc::downgrade(symbols), symbols.len()),
            size,
            content_hash,
            shared: false,
        })
    }

    pub fn symbols(&self) -> Option<Arc<Vec<Symbol>>> {
        match &self.symbols {
            SymbolPayload::Owned(symbols) => Some(Arc::clone(symbols)),
            SymbolPayload::Borrowed(symbols, _) => symbols.upgrade(),
        }
    }

    pub(super) fn len(&self) -> usize {
        match &self.symbols {
            SymbolPayload::Owned(symbols) => symbols.len(),
            SymbolPayload::Borrowed(_, len) => *len,
        }
    }

    pub(super) fn points_to(&self, symbols: &Arc<Vec<Symbol>>) -> bool {
        match &self.symbols {
            SymbolPayload::Owned(own) => Arc::ptr_eq(own, symbols),
            SymbolPayload::Borrowed(weak, _) => weak.as_ptr() == Arc::as_ptr(symbols),
        }
    }

    /// The bytes of one of these beyond the symbols in it.
    pub const OWN_BYTES: usize = COUNTS + size_of::<Self>();
}

/// A file's modification time, to compare and not to read back. Seconds are
/// kept as bytes so that it needs 12 of them instead of `SystemTime`'s 16.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct Mtime {
    seconds: [u8; 8],
    nanoseconds: u32,
}

impl Mtime {
    /// No file's time: its nanoseconds are more than a second has.
    pub(super) const NONE: Self = Self {
        seconds: [0; 8],
        nanoseconds: u32::MAX,
    };
}

impl From<SystemTime> for Mtime {
    fn from(time: SystemTime) -> Self {
        let (before, since) = match time.duration_since(UNIX_EPOCH) {
            Ok(since) => (false, since),
            Err(error) => (true, error.duration()),
        };
        // No file system gives a time whose seconds need the top bit, so it
        // tells the times before 1970 apart.
        let seconds = since.as_secs() | if before { 1 << 63 } else { 0 };
        Self {
            seconds: seconds.to_ne_bytes(),
            nanoseconds: since.subsec_nanos(),
        }
    }
}

impl PartialEq<SystemTime> for Mtime {
    fn eq(&self, other: &SystemTime) -> bool {
        *self == Self::from(*other)
    }
}

/// What was read from a parse of the file here, or proved it unchanged.
#[derive(Clone, Default)]
pub(super) struct Extra {
    pub(super) stamp: Option<Stamp>,
    pub(super) modules: Option<Arc<Vec<RustModule>>>,
    /// Structure-map facts (test regions, trait method previews) that the
    /// multi-file outline derived from the same tree. They share this entry's
    /// freshness key and are dropped with it when the file's content changes.
    pub(super) outline_facts: Option<Arc<OutlineParseFacts>>,
}

impl Extra {
    fn bytes(&self) -> u64 {
        size_of::<Self>() as u64
            + self
                .modules
                .as_deref()
                .map_or(0, |modules| module_bytes(modules))
            + self
                .outline_facts
                .as_deref()
                .map_or(0, OutlineParseFacts::estimated_bytes)
    }
}

/// A copy of one entry, to use after the cache's lock is released.
pub(super) struct CachedSymbols {
    pub(super) mtime: Mtime,
    pub(super) stamp: Option<Stamp>,
    pub(super) size: u64,
    pub(super) content_hash: blake3::Hash,
    pub(super) symbols: Arc<Vec<Symbol>>,
    pub(super) borrowed: bool,
    pub(super) modules: Option<Arc<Vec<RustModule>>>,
    pub(super) has_error: Option<bool>,
    pub(super) outline_facts: Option<Arc<OutlineParseFacts>>,
}

/// One file's entry.
#[derive(Clone)]
pub(super) struct Entry {
    pub(super) mtime: Mtime,
    /// Whether the tree these symbols were extracted from had syntax errors.
    /// `None` when the symbols arrived without a tree (a record or a prewarm
    /// insert). Outline uses it to skip broken files without parsing.
    pub(super) has_error: Option<bool>,
    pub(super) content: Arc<ContentSymbols>,
    extra: Option<Box<Extra>>,
}

impl Entry {
    pub(super) fn new(
        mtime: Mtime,
        has_error: Option<bool>,
        content: Arc<ContentSymbols>,
        extra: Extra,
    ) -> Self {
        let mut entry = Self {
            mtime,
            has_error,
            content,
            extra: None,
        };
        entry.change_extra(|empty| *empty = extra);
        entry
    }

    /// An entry as a fill makes it.
    fn settled(mtime: Mtime, content: Arc<ContentSymbols>) -> Self {
        Self {
            mtime,
            has_error: None,
            content,
            extra: None,
        }
    }

    pub(super) fn extra(&self) -> Option<&Extra> {
        self.extra.as_deref()
    }

    pub(super) fn stamp(&self) -> Option<Stamp> {
        self.extra().and_then(|extra| extra.stamp)
    }

    pub(super) fn cached(&self) -> Option<CachedSymbols> {
        let symbols = self.content.symbols()?;
        let Extra {
            stamp,
            modules,
            outline_facts,
        } = self.extra().cloned().unwrap_or_default();
        Some(CachedSymbols {
            mtime: self.mtime,
            stamp,
            size: self.content.size,
            content_hash: self.content.content_hash,
            symbols,
            borrowed: matches!(self.content.symbols, SymbolPayload::Borrowed(..)),
            modules,
            has_error: self.has_error,
            outline_facts,
        })
    }

    pub(super) fn change_extra(&mut self, change: impl FnOnce(&mut Extra)) {
        let mut extra = self.extra.take().unwrap_or_default();
        change(&mut extra);
        let holds_something =
            extra.stamp.is_some() || extra.modules.is_some() || extra.outline_facts.is_some();
        self.extra = holds_something.then_some(extra);
    }

    /// The bytes held for this cache alone, beyond the entry itself.
    fn bytes(&self) -> u64 {
        let content = if self.content.shared {
            0
        } else {
            usize_to_u64(ContentSymbols::OWN_BYTES).saturating_add(match &self.content.symbols {
                SymbolPayload::Owned(symbols) => symbols_estimated_bytes(symbols),
                SymbolPayload::Borrowed(_, _) => 0,
            })
        };
        content.saturating_add(self.extra_bytes())
    }

    fn extra_bytes(&self) -> u64 {
        self.extra().map_or(0, Extra::bytes)
    }
}

/// How a path is named in the maps.
enum Key<'p> {
    /// Below the root: its parts joined with `/`, as a checkout names files.
    Below(Cow<'p, [u8]>),
    Outside(&'p Path),
}

/// Every cached file's entry, by path.
#[derive(Clone, Default)]
pub struct SymbolEntries {
    root: Option<PathBuf>,
    /// The files below the root as the last fill left them. A file is in this
    /// list or in `below`.
    settled: SettledSymbols,
    below: HashMap<PathName, Entry>,
    /// Files not below the root, and every file while no root is set.
    outside: HashMap<PathBuf, Entry>,
    /// What the entries hold beyond the maps' tables. Names are left out: the
    /// process counts them once for every list that uses them.
    bytes: u64,
    symbols: usize,
}

impl SymbolEntries {
    pub(super) fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Makes `root` the folder that files are named below. Files cached
    /// before it was known are kept; those below another root are not.
    pub(super) fn set_root(&mut self, root: PathBuf) {
        if self.root.as_ref() == Some(&root) {
            return;
        }
        let empty = Self {
            root: Some(root),
            ..Self::default()
        };
        let before = std::mem::replace(self, empty);
        for (path, entry) in before.outside {
            self.insert(&path, entry);
        }
    }

    fn key<'p>(&self, path: &'p Path) -> Key<'p> {
        match self.root().map(|root| path.strip_prefix(root)) {
            Some(Ok(relative)) => Key::Below(joined(relative)),
            _ => Key::Outside(path),
        }
    }

    pub(super) fn get(&self, path: &Path) -> Option<Cow<'_, Entry>> {
        match self.key(path) {
            Key::Below(name) => match self.below.get(&*name) {
                Some(entry) => Some(Cow::Borrowed(entry)),
                None => {
                    let (mtime, content) = self.settled.get(&name)?;
                    Some(Cow::Owned(Entry::settled(mtime, Arc::clone(content))))
                }
            },
            Key::Outside(path) => self.outside.get(path).map(Cow::Borrowed),
        }
    }

    /// Moves the entries that hold only what other checkouts share, and a
    /// time, to the list for them. Called after a fill, which leaves nearly
    /// every entry like that.
    pub(super) fn settle(&mut self) {
        let mut files = self.settled.remaining();
        let before = files.len();
        self.below.retain(|name, entry| {
            let settles =
                entry.content.shared && entry.has_error.is_none() && entry.extra.is_none();
            if settles {
                files.push((name.clone(), entry.mtime, Arc::clone(&entry.content)));
            }
            !settles
        });
        if files.len() == before && !self.settled.keeps_gone() {
            return;
        }
        self.below.shrink_to_fit();
        files.sort_unstable_by(|(a, ..), (b, ..)| a.cmp(b));
        self.settled = SettledSymbols::of(files);
    }

    /// Makes `path`'s entry one that can change, if it is settled.
    fn unsettle(&mut self, name: &[u8]) {
        if let Some((name, mtime, content)) = self.settled.remove(name) {
            self.below.insert(name, Entry::settled(mtime, content));
        }
    }

    /// Changes `path`'s entry, except its content, and keeps the totals.
    pub(super) fn update<T>(
        &mut self,
        path: &Path,
        change: impl FnOnce(&mut Entry) -> T,
    ) -> Option<T> {
        let entry = match self.key(path) {
            Key::Below(name) => {
                self.unsettle(&name);
                self.below.get_mut(&*name)
            }
            Key::Outside(path) => self.outside.get_mut(path),
        }?;
        let before = entry.extra_bytes();
        let result = change(entry);
        self.bytes = self
            .bytes
            .saturating_sub(before)
            .saturating_add(entry.extra_bytes());
        Some(result)
    }

    /// Puts `entry` in place of the one `path` had.
    pub(super) fn insert(&mut self, path: &Path, entry: Entry) {
        self.symbols = self.symbols.saturating_add(entry.content.len());
        self.bytes = self.bytes.saturating_add(entry.bytes());
        let previous = match self.key(path) {
            Key::Below(name) => {
                self.unsettle(&name);
                match self.below.get_mut(&*name) {
                    // Making a name takes a lock of the process's table of
                    // names.
                    Some(place) => Some(std::mem::replace(place, entry)),
                    None => self.below.insert(PathName::new(&name), entry),
                }
            }
            Key::Outside(path) => match self.outside.get_mut(path) {
                Some(place) => Some(std::mem::replace(place, entry)),
                None => {
                    self.bytes = self.bytes.saturating_add(path_bytes(path));
                    self.outside.insert(path.to_path_buf(), entry)
                }
            },
        };
        if let Some(previous) = previous {
            self.forget(&previous);
        }
    }

    /// Whether `path` had an entry.
    pub(super) fn remove(&mut self, path: &Path) -> bool {
        let removed = match self.key(path) {
            Key::Below(name) => {
                self.unsettle(&name);
                self.below.remove(&*name)
            }
            Key::Outside(path) => self.outside.remove_entry(path).map(|(path, entry)| {
                self.bytes = self.bytes.saturating_sub(path_bytes(&path));
                entry
            }),
        };
        removed.inspect(|entry| self.forget(entry)).is_some()
    }

    /// Takes an entry that left the maps out of the totals.
    fn forget(&mut self, entry: &Entry) {
        self.symbols = self.symbols.saturating_sub(entry.content.len());
        self.bytes = self.bytes.saturating_sub(entry.bytes());
    }

    pub(super) fn len(&self) -> usize {
        self.settled.len() + self.below.len() + self.outside.len()
    }

    /// The symbols of all entries, and the bytes beyond the maps' tables.
    pub(super) fn totals(&self) -> (usize, u64) {
        let root = self.root().map_or(0, path_bytes);
        (self.symbols, self.bytes.saturating_add(root))
    }

    /// The bytes of the maps' own tables, occupied slots and free ones, and
    /// of what is this cache's own of the settled entries.
    pub(super) fn table_bytes(&self) -> usize {
        self.settled.own_bytes()
            + hash_table_bytes(self.below.capacity(), size_of::<(PathName, Entry)>())
            + hash_table_bytes(self.outside.capacity(), size_of::<(PathBuf, Entry)>())
    }

    /// [`Self::totals`] from a walk over every entry, to check the running
    /// totals against.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn recounted_totals(&self) -> (usize, u64) {
        let entries = || self.below.values().chain(self.outside.values());
        (
            entries()
                .map(|entry| &entry.content)
                .chain(self.settled.iter().map(|(_, _, content)| content))
                .map(|content| content.len())
                .sum(),
            entries().map(Entry::bytes).sum::<u64>()
                + self
                    .outside
                    .keys()
                    .map(|path| path_bytes(path))
                    .sum::<u64>()
                + self.root().map_or(0, path_bytes),
        )
    }

    /// The names of the files below the root, in path order.
    #[cfg(any(test, feature = "test-support"))]
    pub(super) fn names(&self) -> Vec<PathName> {
        let settled = self.settled.iter().map(|(name, ..)| name);
        let mut names = settled
            .chain(self.below.keys())
            .cloned()
            .collect::<Vec<_>>();
        names.sort_unstable();
        names
    }
}

/// `relative`'s parts joined with `/`. Two paths that are equal as [`Path`]s
/// give the same bytes.
fn joined(relative: &Path) -> Cow<'_, [u8]> {
    let bytes = relative.as_os_str().as_encoded_bytes();
    // `Path` skips empty parts and `.` between separators. Any part that
    // starts with a dot takes the slow way, which gives the same.
    let plain =
        MAIN_SEPARATOR == '/' && !bytes.windows(2).any(|pair| pair == b"//" || pair == b"/.");
    if plain {
        return Cow::Borrowed(bytes);
    }
    let mut joined = Vec::with_capacity(bytes.len());
    for part in relative.components() {
        if part == Component::CurDir {
            continue;
        }
        if !joined.is_empty() {
            joined.push(b'/');
        }
        joined.extend_from_slice(part.as_os_str().as_encoded_bytes());
    }
    Cow::Owned(joined)
}

#[cfg(test)]
mod settled_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn entry(symbols: usize, extra: Extra) -> Entry {
        let symbol = Symbol {
            name: "item".to_string(),
            kind: crate::symbols::SymbolKind::Function,
            range: crate::symbols::Range {
                start_line: 0,
                start_col: 0,
                end_line: 1,
                end_col: 1,
            },
            signature: None,
            scope_chain: Vec::new(),
            exported: true,
            parent: None,
        };
        let content =
            ContentSymbols::private(Arc::new(vec![symbol; symbols]), 1, blake3::hash(b"x"));
        Entry::new(UNIX_EPOCH.into(), None, content, extra)
    }

    fn modules() -> Extra {
        Extra {
            modules: Some(Arc::default()),
            ..Extra::default()
        }
    }

    /// Every open checkout holds an entry for each parsed file.
    #[test]
    fn an_entry_takes_48_bytes_with_its_name() {
        assert_eq!(size_of::<(PathName, Entry)>(), 48);
    }

    #[test]
    fn a_path_is_one_file_however_it_is_spelled() {
        let root = std::env::temp_dir().join("symbol-entries");
        let mut entries = SymbolEntries::default();
        let early = root.join("early.rs");
        entries.insert(&early, entry(1, Extra::default()));
        assert_eq!(entries.outside.len(), 1, "no root is known yet");
        entries.set_root(root.clone());
        assert_eq!((entries.below.len(), entries.outside.len()), (1, 0));
        assert!(entries.get(&early).is_some());

        entries.insert(&root.join("src/.hidden/a.rs"), entry(2, Extra::default()));
        for same in [
            "src/.hidden/a.rs",
            "src//.hidden/./a.rs",
            "./src/.hidden/a.rs",
        ] {
            let found = entries.get(&root.join(same)).expect(same);
            assert_eq!(found.content.len(), 2);
        }
        for other in ["src/.hidden", "src/hidden/a.rs", "a.rs"] {
            assert!(entries.get(&root.join(other)).is_none(), "{other}");
        }
        assert_eq!(entries.names(), [&b"early.rs"[..], b"src/.hidden/a.rs"]);
        // The checkout's own lists hold this very name.
        let name = PathName::new(b"src/.hidden/a.rs");
        assert!(std::ptr::eq(&*name, &*entries.names()[1]));

        let elsewhere = std::env::temp_dir().join("symbol-elsewhere/a.rs");
        entries.insert(&elsewhere, entry(3, Extra::default()));
        assert_eq!(entries.outside.len(), 1);
        assert!(entries.get(&elsewhere).is_some());
        assert_eq!(entries.totals(), entries.recounted_totals());

        // Another root keeps no names of this one's files.
        entries.set_root(std::env::temp_dir().join("symbol-elsewhere"));
        assert_eq!(entries.names(), [&b"a.rs"[..]]);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries.totals(), entries.recounted_totals());
    }

    #[test]
    fn totals_follow_every_change() {
        let root = std::env::temp_dir().join("symbol-totals");
        let mut entries = SymbolEntries::default();
        entries.set_root(root.clone());
        let check = |entries: &SymbolEntries, step: &str| {
            assert_eq!(entries.totals(), entries.recounted_totals(), "{step}");
        };
        let paths = [root.join("a.rs"), std::env::temp_dir().join("outside.rs")];
        for path in &paths {
            entries.insert(path, entry(2, Extra::default()));
            check(&entries, "insert");
            entries.insert(path, entry(5, modules()));
            check(&entries, "replace");
            entries.update(path, |entry| {
                entry.change_extra(|extra| extra.modules = None)
            });
            check(&entries, "update");
            assert!(entries.get(path).unwrap().extra().is_none());
        }
        assert_eq!(entries.totals().0, 10);
        for path in &paths {
            assert!(entries.remove(path));
            assert!(!entries.remove(path));
            check(&entries, "remove");
        }
        assert_eq!(entries.totals(), (0, path_bytes(&root)));
    }

    #[test]
    fn modification_times_differ_exactly_when_the_system_times_do() {
        let times = [0, 1, 999_999_999, 1_000_000_000, 1_700_000_000_123_456_789]
            .map(Duration::from_nanos)
            .into_iter()
            .flat_map(|since| [UNIX_EPOCH + since, UNIX_EPOCH - since])
            .collect::<Vec<_>>();
        for a in &times {
            for b in &times {
                assert_eq!(Mtime::from(*a) == *b, a == b, "{a:?} and {b:?}");
            }
        }
    }
}

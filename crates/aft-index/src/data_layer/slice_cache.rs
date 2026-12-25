//! One byte-budgeted cache of decoded call-graph files, shared by every
//! checkout of the process.
//!
//! A call-graph command decodes the stored files it walks into
//! [`FileSlice`]s. Decoded, a file takes roughly ten times its stored size
//! (on AFT's own repository about 880 MB for a 74 MB stored graph), and one
//! `impact` or `trace_to` walks most of a repository. Kept per checkout with
//! no limit, every checkout that ever answered such a command held its whole
//! decoded graph until it was released, idle worktrees included. Decoding a
//! file again takes well under a millisecond for most files, so a bounded
//! cache that keeps the recently used files of all checkouts costs little
//! time and caps the memory.
//!
//! Worktrees of one repository store the same facts about most files, so a
//! stored file is cached once for all of them, under its fragment's key: that
//! key covers the file's content, its path and how it was resolved, which is
//! all a decoded file is made of. An entry remembers which open sets of files
//! used it and goes with the last of them, so closed checkouts leave nothing
//! behind.

use aft_store::cache::ByteLru;
use aft_store::graph::FragmentKey;
use std::cell::RefCell;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use super::slice::FileSlice;

/// The cache's budget: what decoded call-graph files of all checkouts may
/// hold together. Large enough for a few repositories' worth of the files
/// commands keep coming back to; a whole-graph walk of a large repository
/// evicts as it goes rather than growing past it.
pub(crate) const BUDGET_BYTES: usize = 256 << 20;

/// A process-wide id for one opened set of call-graph files: the stored files
/// of a publication, or the files one refresh resolved again.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug, PartialOrd, Ord)]
pub(crate) struct SourceToken(u64);

impl SourceToken {
    pub(crate) fn next() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        Self(NEXT.fetch_add(1, Ordering::Relaxed))
    }
}

// A token is a plain number; the files it names are counted by the cache.
aft_store::heap_bytes_none!(SourceToken);

/// Counters for the memory census.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub(crate) struct SliceCacheStats {
    pub budget_bytes: usize,
    /// Measured bytes of the decoded files held right now.
    pub resident_bytes: usize,
    pub slices: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

pub(crate) struct SliceCache {
    budget: usize,
    state: Mutex<State>,
}

/// What names a decoded file, together with its path.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Name {
    /// A stored file: every set that names this fragment reads the same.
    Stored(FragmentKey),
    /// A file only this set holds, not stored yet.
    Own(SourceToken),
}

impl Name {
    fn of(source: SourceToken, fragment: Option<FragmentKey>) -> Self {
        fragment.map_or(Self::Own(source), Self::Stored)
    }
}

struct Cached {
    slice: Arc<FileSlice>,
    /// The open sets that used the file since it was cached. The cache's lock
    /// guards it with the rest of the state.
    users: RefCell<Vec<SourceToken>>,
}

impl Cached {
    fn used_by(&self, source: SourceToken) -> Arc<FileSlice> {
        let mut users = self.users.borrow_mut();
        if !users.contains(&source) {
            users.push(source);
        }
        Arc::clone(&self.slice)
    }
}

struct State {
    entries: ByteLru<(Name, String), Cached>,
    hits: u64,
    misses: u64,
}

/// The process's cache.
pub(crate) fn shared() -> &'static SliceCache {
    static CACHE: OnceLock<SliceCache> = OnceLock::new();
    CACHE.get_or_init(|| SliceCache::new(BUDGET_BYTES))
}

impl SliceCache {
    pub(crate) fn new(budget_bytes: usize) -> Self {
        Self {
            budget: budget_bytes,
            state: Mutex::new(State {
                entries: ByteLru::new(budget_bytes),
                hits: 0,
                misses: 0,
            }),
        }
    }

    /// The cached slice of `path` for `source`, counted as a hit or a miss.
    /// `fragment` is the key of the file's stored fragment, or `None` for a
    /// file that is not stored, which no other set can share.
    pub(crate) fn get(
        &self,
        source: SourceToken,
        fragment: Option<FragmentKey>,
        path: &str,
    ) -> Option<Arc<FileSlice>> {
        let mut state = self.lock();
        let key = (Name::of(source, fragment), path.to_string());
        let cached = state.entries.get(&key).map(|cached| cached.used_by(source));
        let Some(slice) = cached else {
            state.misses += 1;
            return None;
        };
        state.hits += 1;
        Some(slice)
    }

    /// Caches `slice`, evicting the least recently used files past the
    /// budget. A slice larger than the whole budget is not kept: the caller
    /// still has it for the command that decoded it. Returns the cached copy
    /// when another thread decoded the same file first.
    pub(crate) fn insert(
        &self,
        source: SourceToken,
        fragment: Option<FragmentKey>,
        path: &str,
        slice: Arc<FileSlice>,
    ) -> Arc<FileSlice> {
        let bytes = {
            let mut seen = aft_store::heap::Seen::new();
            aft_store::heap::HeapBytes::heap_bytes(&*slice, &mut seen)
                + std::mem::size_of::<FileSlice>()
                + path.len()
        };
        let mut state = self.lock();
        let key = (Name::of(source, fragment), path.to_string());
        if let Some(cached) = state.entries.peek(&key) {
            return cached.used_by(source);
        }
        let cached = Cached {
            slice: Arc::clone(&slice),
            users: RefCell::new(vec![source]),
        };
        state.entries.insert(key, cached, bytes, |_| {});
        slice
    }

    /// Notes that `source` is closed. The files only it used go at once rather
    /// than waiting for eviction; one that another open set used stays.
    pub(crate) fn forget(&self, source: SourceToken) {
        let mut state = self.lock();
        let doomed = state
            .entries
            .keys()
            .filter(|key| {
                let cached = state.entries.peek(*key).expect("a listed key is cached");
                let mut users = cached.users.borrow_mut();
                users.retain(|user| *user != source);
                users.is_empty()
            })
            .cloned()
            .collect::<Vec<_>>();
        for key in doomed {
            state.entries.remove(&key);
        }
    }

    /// `None` while another thread holds the cache: the census never waits.
    pub(crate) fn stats(&self) -> Option<SliceCacheStats> {
        let state = match self.state.try_lock() {
            Ok(state) => state,
            Err(std::sync::TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return None,
        };
        let (resident_bytes, slices, evictions) = state.entries.stats();
        Some(SliceCacheStats {
            budget_bytes: self.budget,
            resident_bytes,
            slices,
            hits: state.hits,
            misses: state.misses,
            evictions,
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slice(name: &str) -> Arc<FileSlice> {
        Arc::new(FileSlice::empty_for_test(name))
    }

    #[test]
    fn the_least_recently_used_file_is_evicted_past_the_budget() {
        let probe = slice("a.rs");
        let one = {
            let cache = SliceCache::new(usize::MAX);
            let token = SourceToken::next();
            cache.insert(token, None, "a.rs", Arc::clone(&probe));
            cache.stats().unwrap().resident_bytes
        };
        // Room for two files, not three.
        let cache = SliceCache::new(one * 2 + one / 2);
        let token = SourceToken::next();
        cache.insert(token, None, "a.rs", slice("a.rs"));
        cache.insert(token, None, "b.rs", slice("b.rs"));
        // Using a.rs makes b.rs the oldest.
        assert!(cache.get(token, None, "a.rs").is_some());
        cache.insert(token, None, "c.rs", slice("c.rs"));
        assert!(cache.get(token, None, "b.rs").is_none());
        assert!(cache.get(token, None, "a.rs").is_some());
        assert!(cache.get(token, None, "c.rs").is_some());
        let stats = cache.stats().unwrap();
        assert_eq!((stats.slices, stats.evictions), (2, 1));
        assert!(stats.resident_bytes <= stats.budget_bytes);
    }

    #[test]
    fn forgetting_a_source_releases_only_its_files() {
        let cache = SliceCache::new(usize::MAX);
        let (first, second) = (SourceToken::next(), SourceToken::next());
        cache.insert(first, None, "a.rs", slice("a.rs"));
        cache.insert(second, None, "a.rs", slice("a.rs"));
        cache.forget(first);
        assert!(cache.get(first, None, "a.rs").is_none());
        assert!(cache.get(second, None, "a.rs").is_some());
        assert_eq!(cache.stats().unwrap().slices, 1);
    }

    fn fragment(number: u8) -> Option<FragmentKey> {
        let digest = aft_store::ids::Digest128::from_bytes([number; 16]);
        Some(FragmentKey::from_digest(digest))
    }

    #[test]
    fn a_stored_file_is_cached_once_for_every_set_that_names_its_fragment() {
        let cache = SliceCache::new(usize::MAX);
        let (first, second) = (SourceToken::next(), SourceToken::next());
        let kept = cache.insert(first, fragment(1), "a.rs", slice("a.rs"));
        assert!(Arc::ptr_eq(
            &kept,
            &cache.get(second, fragment(1), "a.rs").unwrap()
        ));
        // Another resolution of the file, and another file, are others.
        assert!(cache.get(second, fragment(2), "a.rs").is_none());
        assert!(cache.get(second, fragment(1), "b.rs").is_none());
        assert_eq!(cache.stats().unwrap().slices, 1);
    }

    #[test]
    fn a_stored_file_goes_with_the_last_set_that_used_it() {
        let cache = SliceCache::new(usize::MAX);
        let sources: [SourceToken; 3] = std::array::from_fn(|_| SourceToken::next());
        for source in sources {
            cache.insert(source, fragment(1), "a.rs", slice("a.rs"));
        }
        cache.insert(sources[0], fragment(2), "b.rs", slice("b.rs"));
        cache.forget(sources[0]);
        assert_eq!(cache.stats().unwrap().slices, 1, "b.rs had one user");
        cache.forget(sources[2]);
        assert!(cache.get(sources[1], fragment(1), "a.rs").is_some());
        cache.forget(sources[1]);
        let stats = cache.stats().unwrap();
        assert_eq!((stats.slices, stats.resident_bytes), (0, 0));
        assert_eq!(stats.evictions, 0);
    }

    #[test]
    fn a_file_is_cached_once_per_source() {
        let cache = SliceCache::new(usize::MAX);
        let token = SourceToken::next();
        let first = cache.insert(token, None, "a.rs", slice("a.rs"));
        let second = cache.insert(token, None, "a.rs", slice("a.rs"));
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(cache.stats().unwrap().slices, 1);
    }
}

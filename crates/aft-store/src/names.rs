//! One process-wide table of path names.
//!
//! Every open checkout keeps several lists with one entry per file, and most
//! worktrees of a repository hold the same paths. A list that keeps a
//! [`PathName`] shares the path's bytes with every other list of the process
//! instead of owning a copy.
//!
//! The table is locked only to make a name: when a stored state is decoded, a
//! folder is scanned or an edit is recorded. Reading, comparing, copying and
//! dropping a name never touch it. It is split into shards, each with its own
//! lock, and a decoded state's names are made shard by shard, so checkouts
//! that open at once seldom wait for each other.
//!
//! The table itself holds each name too, so a name outlives its last user
//! until its shard is swept. A shard is swept when it is about to hold twice
//! the names the last sweep left in it. That keeps the names nobody uses to at
//! most as many as were in use, and spreads the sweeps' cost over the names
//! made; one sweep walks one shard, a small part of the table.

use std::borrow::Borrow;
use std::cmp::Ordering;
use std::collections::HashMap;
use std::collections::hash_map::{Entry, RandomState};
use std::fmt;
use std::hash::{BuildHasher, BuildHasherDefault, Hash, Hasher};
use std::ops::Deref;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError, TryLockError};

use crate::heap;

const SHARDS: usize = 64;
/// A shard with fewer names than this is not swept.
const SWEEP_FLOOR: usize = 64;

static TABLE: LazyLock<Table> = LazyLock::new(Table::default);

/// A path's bytes, shared by every holder of the same path in this process.
///
/// It compares, orders, hashes and borrows exactly as its bytes, which need
/// not be UTF-8.
#[derive(Clone)]
pub struct PathName(Arc<[u8]>);

impl PathName {
    /// The name with these bytes.
    #[must_use]
    pub fn new(bytes: &[u8]) -> Self {
        TABLE.name(bytes)
    }

    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    /// The path as text; `None` when it is not UTF-8.
    #[must_use]
    pub fn to_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.0).ok()
    }

    /// An empty name that is not in the table, to fill a field until its real
    /// name is made.
    pub(crate) fn placeholder() -> Self {
        Self(Arc::from([]))
    }

    /// Whether both share one allocation.
    #[cfg(test)]
    pub(crate) fn shares_with(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Deref for PathName {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl AsRef<[u8]> for PathName {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Borrow<[u8]> for PathName {
    fn borrow(&self) -> &[u8] {
        &self.0
    }
}

impl PartialEq for PathName {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0 == other.0
    }
}

impl Eq for PathName {}

impl Ord for PathName {
    fn cmp(&self, other: &Self) -> Ordering {
        if Arc::ptr_eq(&self.0, &other.0) {
            Ordering::Equal
        } else {
            self.0.cmp(&other.0)
        }
    }
}

impl PartialOrd for PathName {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

// `Borrow<[u8]>` requires the hash of the bytes.
impl Hash for PathName {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.0.hash(state);
    }
}

impl fmt::Debug for PathName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&String::from_utf8_lossy(&self.0), f)
    }
}

impl PartialEq<[u8]> for PathName {
    fn eq(&self, other: &[u8]) -> bool {
        *self.0 == *other
    }
}

impl PartialEq<&[u8]> for PathName {
    fn eq(&self, other: &&[u8]) -> bool {
        *self.0 == **other
    }
}

impl PartialEq<Vec<u8>> for PathName {
    fn eq(&self, other: &Vec<u8>) -> bool {
        *self.0 == **other
    }
}

impl<const N: usize> PartialEq<&[u8; N]> for PathName {
    fn eq(&self, other: &&[u8; N]) -> bool {
        *self.0 == **other
    }
}

impl From<&[u8]> for PathName {
    fn from(bytes: &[u8]) -> Self {
        Self::new(bytes)
    }
}

impl<const N: usize> From<&[u8; N]> for PathName {
    fn from(bytes: &[u8; N]) -> Self {
        Self::new(bytes)
    }
}

impl From<Vec<u8>> for PathName {
    fn from(bytes: Vec<u8>) -> Self {
        Self::new(&bytes)
    }
}

impl From<&str> for PathName {
    fn from(path: &str) -> Self {
        Self::new(path.as_bytes())
    }
}

// A name's bytes are the table's, which the census counts once for every
// list that holds them (see `memory`).
crate::heap_bytes_none!(PathName);

/// Names gathered one after another and made together, so a list of thousands
/// takes each shard's lock once.
#[derive(Default)]
pub(crate) struct NameBatch {
    bytes: Vec<u8>,
    /// Where each name ends in `bytes`; it starts where the one before ends.
    ends: Vec<usize>,
}

impl NameBatch {
    pub(crate) fn with_capacity(names: usize) -> Self {
        Self {
            bytes: Vec::new(),
            ends: Vec::with_capacity(names),
        }
    }

    fn range(&self, index: usize) -> std::ops::Range<usize> {
        let start = index.checked_sub(1).map_or(0, |before| self.ends[before]);
        start..self.ends[index]
    }

    /// Adds the name made of the last one's first `shared` bytes and
    /// `suffix`. Returns whether it sorts after the last one, or `None`, with
    /// nothing added, when the last one is shorter than `shared`.
    pub(crate) fn push(&mut self, shared: usize, suffix: &[u8]) -> Option<bool> {
        let last = match self.ends.len().checked_sub(1) {
            Some(index) => self.range(index),
            None => 0..0,
        };
        if shared > last.len() {
            return None;
        }
        let start = self.bytes.len();
        self.bytes
            .extend_from_within(last.start..last.start + shared);
        self.bytes.extend_from_slice(suffix);
        let after = self.ends.is_empty() || self.bytes[start..] > self.bytes[last];
        self.ends.push(self.bytes.len());
        Some(after)
    }

    /// Every name, in the order they were added.
    pub(crate) fn finish(self) -> Vec<PathName> {
        TABLE.names(&self)
    }
}

/// What the table holds, for the memory census.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct NamesMemory {
    /// Names in the table, those waiting for a sweep included.
    pub names: usize,
    /// Bytes of the names and of the table.
    pub bytes: usize,
    /// Parts of the table another thread held, which are not counted.
    pub locked_parts: usize,
}

/// What the process's path names take in memory. Never waits, and reads only
/// running totals.
#[must_use]
pub fn memory() -> NamesMemory {
    TABLE.memory()
}

/// Drops every name of the process that only the table holds, and says
/// whether it still has the name `bytes`.
#[cfg(test)]
pub(crate) fn has_after_sweep(bytes: &[u8]) -> bool {
    let hash = TABLE.hasher.hash_one(bytes);
    let mut shard = TABLE.lock(Table::shard_of(hash));
    shard.sweep();
    shard
        .by_hash
        .get(&hash)
        .is_some_and(|name| **name == *bytes)
}

struct Table {
    hasher: RandomState,
    shards: [Mutex<Shard>; SHARDS],
}

impl Default for Table {
    fn default() -> Self {
        Self {
            hasher: RandomState::new(),
            shards: std::array::from_fn(|_| Mutex::default()),
        }
    }
}

impl Table {
    /// The shard of a name with this hash. The bits are ones the shard's own
    /// map uses least: it takes the lowest and the highest.
    const fn shard_of(hash: u64) -> usize {
        (hash >> 40) as usize % SHARDS
    }

    fn lock(&self, shard: usize) -> MutexGuard<'_, Shard> {
        self.shards[shard]
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn name(&self, bytes: &[u8]) -> PathName {
        let hash = self.hasher.hash_one(bytes);
        self.lock(Self::shard_of(hash)).name(hash, bytes)
    }

    fn names(&self, batch: &NameBatch) -> Vec<PathName> {
        let hashes = (0..batch.ends.len())
            .map(|index| self.hasher.hash_one(&batch.bytes[batch.range(index)]))
            .collect::<Vec<_>>();
        // The names' indexes grouped by shard: `starts[shard]` is where the
        // shard's group starts in `order`.
        let mut starts = [0; SHARDS + 1];
        for hash in &hashes {
            starts[Self::shard_of(*hash) + 1] += 1;
        }
        for shard in 0..SHARDS {
            starts[shard + 1] += starts[shard];
        }
        let mut next = starts;
        let mut order = vec![0; hashes.len()];
        for (index, hash) in hashes.iter().enumerate() {
            let place = &mut next[Self::shard_of(*hash)];
            order[*place] = index;
            *place += 1;
        }
        let mut names = vec![None; hashes.len()];
        for shard in 0..SHARDS {
            let group = &order[starts[shard]..starts[shard + 1]];
            if group.is_empty() {
                continue;
            }
            let mut shard = self.lock(shard);
            for index in group {
                let bytes = &batch.bytes[batch.range(*index)];
                names[*index] = Some(shard.name(hashes[*index], bytes));
            }
        }
        names
            .into_iter()
            .map(|name| name.expect("every index is in one group"))
            .collect()
    }

    fn memory(&self) -> NamesMemory {
        let mut memory = NamesMemory::default();
        for shard in &self.shards {
            let shard = match shard.try_lock() {
                Ok(shard) => shard,
                Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    memory.locked_parts += 1;
                    continue;
                }
            };
            memory.names += shard.len();
            memory.bytes += shard.name_bytes
                + heap::hash_table_bytes(shard.by_hash.capacity(), size_of::<(u64, Arc<[u8]>)>())
                + shard.collided.capacity() * size_of::<Arc<[u8]>>();
        }
        memory
    }
}

/// A map key that is already a hash is its own hash.
#[derive(Default)]
struct Hashed(u64);

impl Hasher for Hashed {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, _: &[u8]) {
        unreachable!("the keys are u64 hashes");
    }

    fn write_u64(&mut self, hash: u64) {
        self.0 = hash;
    }
}

#[derive(Default)]
struct Shard {
    /// Names by the hash of their bytes, so growing the map never reads the
    /// names again.
    by_hash: HashMap<u64, Arc<[u8]>, BuildHasherDefault<Hashed>>,
    /// Names whose hash another name in `by_hash` had first. The hash has 64 bits
    /// and a random key, so this stays empty in practice.
    collided: Vec<Arc<[u8]>>,
    /// Bytes of the names' allocations.
    name_bytes: usize,
    /// How many names the last sweep left.
    swept: usize,
}

impl Shard {
    fn len(&self) -> usize {
        self.by_hash.len() + self.collided.len()
    }

    fn name(&mut self, hash: u64, bytes: &[u8]) -> PathName {
        // The name in `by_hash` can have left it while one with the same hash
        // stayed in `collided`, so both are searched.
        let mut known = self.by_hash.get(&hash).into_iter().chain(&self.collided);
        if let Some(name) = known.find(|name| ***name == *bytes) {
            return PathName(Arc::clone(name));
        }
        if self.len() >= (2 * self.swept).max(SWEEP_FLOOR) {
            self.sweep();
        }
        let name = Arc::<[u8]>::from(bytes);
        self.name_bytes += heap::COUNTS + name.len();
        match self.by_hash.entry(hash) {
            Entry::Vacant(place) => {
                place.insert(Arc::clone(&name));
            }
            Entry::Occupied(_) => self.collided.push(Arc::clone(&name)),
        }
        PathName(name)
    }

    /// Drops the names only the table holds. Nobody can start to hold one of
    /// them meanwhile: that takes this shard's lock or a holder to copy.
    fn sweep(&mut self) {
        let mut name_bytes = 0;
        let mut held = |name: &Arc<[u8]>| {
            let held = Arc::strong_count(name) > 1;
            if held {
                name_bytes += heap::COUNTS + name.len();
            }
            held
        };
        self.by_hash.retain(|_, name| held(name));
        self.collided.retain(|name| held(name));
        self.name_bytes = name_bytes;
        self.swept = self.len();
        // A map keeps its size when entries leave it, so a repository closed
        // long ago would leave an almost empty one.
        if self.by_hash.capacity() > 4 * self.swept + SWEEP_FLOOR {
            self.by_hash.shrink_to(2 * self.swept);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};

    /// Two of these are the same name to the table's map, although their
    /// bytes differ.
    fn colliding(shard: &mut Shard) -> [PathName; 3] {
        [
            shard.name(7, b"one"),
            shard.name(7, b"two"),
            shard.name(7, b"three"),
        ]
    }

    #[test]
    fn a_name_behaves_as_its_bytes() {
        let bytes: [&[u8]; 6] = [b"", b"a", b"a/b", b"a.rs", b"\xff\xfe", b"na\xefve"];
        for a in bytes {
            for b in bytes {
                let (left, right) = (PathName::new(a), PathName::new(b));
                assert_eq!(left == right, a == b);
                assert_eq!(left.cmp(&right), a.cmp(b));
                assert_eq!(left.shares_with(&right), a == b);
            }
            let name = PathName::new(a);
            assert_eq!(&*name, a);
            assert_eq!(name.to_str(), std::str::from_utf8(a).ok());
            let hasher = RandomState::new();
            assert_eq!(hasher.hash_one(&name), hasher.hash_one(a));
        }
        let set = bytes.map(PathName::new).into_iter().collect::<HashSet<_>>();
        let map = bytes
            .map(|bytes| (PathName::new(bytes), bytes))
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        for bytes in bytes {
            assert!(set.contains(bytes));
            assert_eq!(map.get(bytes), Some(&bytes));
        }
        assert!(!set.contains(&b"b"[..]));
    }

    #[test]
    fn names_made_in_a_batch_are_the_ones_made_one_by_one() {
        let mut batch = NameBatch::with_capacity(3);
        assert_eq!(batch.push(1, b"x"), None, "nothing to share with");
        assert_eq!(batch.push(0, b""), Some(true));
        assert_eq!(batch.push(0, b"batch/b"), Some(true));
        assert_eq!(batch.push(6, b"c.rs"), Some(true));
        assert_eq!(batch.push(11, b""), None, "longer than the last one");
        assert_eq!(batch.push(7, b""), Some(false), "a prefix sorts before");
        assert_eq!(batch.push(7, b""), Some(false), "and so does an equal one");
        let names = batch.finish();
        let expected: [&[u8]; 5] = [b"", b"batch/b", b"batch/c.rs", b"batch/c", b"batch/c"];
        assert_eq!(names, expected);
        for (name, bytes) in names.iter().zip(expected) {
            assert!(name.shares_with(&PathName::new(bytes)));
        }
        assert!(NameBatch::default().finish().is_empty());
    }

    #[test]
    fn names_with_one_hash_stay_apart() {
        let mut shard = Shard::default();
        let names = colliding(&mut shard);
        assert_eq!(
            names.each_ref().map(|name| &**name),
            [&b"one"[..], b"two", b"three"]
        );
        let again = colliding(&mut shard);
        for (name, again) in names.iter().zip(&again) {
            assert!(name.shares_with(again));
        }
        assert_eq!(shard.len(), 3);
        let [one, two, three] = names;
        drop((again, one, two));
        shard.sweep();
        assert_eq!(shard.len(), 1);
        assert!(shard.name(7, b"three").shares_with(&three));
    }

    #[test]
    fn a_name_leaves_the_table_after_its_last_user() {
        let table = Table::default();
        let kept = (0..10_000)
            .map(|index| table.name(format!("kept/{index}").as_bytes()))
            .collect::<Vec<_>>();
        for index in 0..200_000 {
            drop(table.name(format!("gone/{index}").as_bytes()));
        }
        let memory = table.memory();
        assert!(memory.names >= kept.len());
        assert!(
            memory.names <= 2 * kept.len() + SHARDS * SWEEP_FLOOR,
            "{memory:?}"
        );
        for shard in &table.shards {
            shard.lock().unwrap().sweep();
        }
        let memory = table.memory();
        assert_eq!(memory.names, kept.len());
        for (index, name) in kept.iter().enumerate() {
            assert!(name.shares_with(&table.name(format!("kept/{index}").as_bytes())));
        }
        drop(kept);
        for shard in &table.shards {
            shard.lock().unwrap().sweep();
        }
        let empty = table.memory();
        assert_eq!(empty.names, 0);
        assert!(empty.bytes < memory.bytes / 4, "{empty:?}");
        assert_eq!(empty.locked_parts, 0);
    }

    #[test]
    fn the_census_counts_the_names_and_never_waits() {
        let table = Table::default();
        assert_eq!(table.memory(), NamesMemory::default());
        let name = table.name(b"src/lib.rs");
        let memory = table.memory();
        assert_eq!(memory.names, 1);
        assert_eq!(
            memory.bytes,
            heap::COUNTS + 10 + heap::hash_table_bytes(3, 24),
        );
        assert_eq!(heap::heap_bytes_of(&name), 0, "counted by the table alone");
        let held = table.shards[0].lock().unwrap();
        assert_eq!(table.memory().locked_parts, 1);
        drop(held);
    }

    #[test]
    fn threads_that_make_the_same_names_share_them() {
        let table = Table::default();
        let made = std::thread::scope(|scope| {
            let threads = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        (0..2_000)
                            .map(|index| table.name(format!("src/{index}.rs").as_bytes()))
                            .collect::<Vec<_>>()
                    })
                })
                .collect::<Vec<_>>();
            threads
                .into_iter()
                .map(|thread| thread.join().unwrap())
                .collect::<Vec<_>>()
        });
        for names in &made[1..] {
            for (name, first) in names.iter().zip(&made[0]) {
                assert!(name.shares_with(first));
            }
        }
        assert_eq!(table.memory().names, 2_000);
    }
}

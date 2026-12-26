//! Lists with an entry per file, whose equal parts are held once.
//!
//! Every open checkout keeps several lists over all its files, and the
//! worktrees of a repository differ in few of them. A [`SharedList`] is cut
//! into blocks of about [`BLOCK_FILES`] files. A block never changes: a list
//! that differs in one file is made anew and finds every other block in the
//! process's [`BlockTable`] for its entries, by a hash of the block's content,
//! compared before it is taken.
//!
//! Where a block ends depends on the names in it alone and not on their
//! position, so a file that is added or removed changes the block it is in and
//! none after it. For the same reason an entry must not hold anything that
//! counts over the whole list, such as a position in it.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::hash::{DefaultHasher, Hasher};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError, Weak};

use crate::heap::{COUNTS, HeapBytes, Seen, hash_table_bytes};

/// How many files a block holds on average. Twenty changed files spread over
/// twelve thousand leave a tenth of the blocks to one checkout; blocks of 256
/// would leave it four tenths.
pub const BLOCK_FILES: usize = 1 << BLOCK_BITS;
const BLOCK_BITS: u32 = 6;

/// A table with fewer entries than this is not swept.
const SWEEP_FLOOR: usize = 256;

/// One file's entry in a [`SharedList`].
pub trait ListEntry: PartialEq + HeapBytes {
    /// The file's path. A list is in the order of its paths.
    fn path(&self) -> &[u8];

    /// Tells `state` what usually differs between two entries of one path.
    /// Leaving something out costs sharing, never correctness.
    fn differs_by(&self, state: &mut DefaultHasher);
}

/// Whether a block ends with the file of this name.
fn ends_block(path: &[u8]) -> bool {
    const MIX: u64 = 0x517c_c1b7_2722_0a95;
    let hash = path.chunks(8).fold(0u64, |hash, part| {
        let mut bytes = [0; 8];
        bytes[..part.len()].copy_from_slice(part);
        (hash.rotate_left(5) ^ u64::from_le_bytes(bytes)).wrapping_mul(MIX)
    });
    hash >> (u64::BITS - BLOCK_BITS) == 0
}

/// Entries in a box of their own: a table keeps weak references, and those
/// keep the shared allocation after the last list is gone, which must not be
/// the entries.
type Block<E> = Arc<Box<[E]>>;

#[derive(Debug)]
struct Slot<E> {
    block: Weak<Box<[E]>>,
    /// The block's bytes, its own allocation included.
    bytes: usize,
}

#[derive(Debug)]
struct State<E> {
    slots: Option<HashMap<u64, Slot<E>>>,
    /// How many slots the last sweep left.
    swept: usize,
}

/// The blocks of every list with entries of one kind, in a static of the
/// crate that makes those lists. It holds none of them: a block goes with the
/// last list that has it.
#[derive(Debug)]
pub struct BlockTable<E>(Mutex<State<E>>);

/// What a [`BlockTable`]'s blocks take in memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct BlocksMemory {
    pub blocks: usize,
    /// Bytes of the blocks and of the table.
    pub bytes: usize,
}

impl<E: ListEntry> Default for BlockTable<E> {
    fn default() -> Self {
        Self::new()
    }
}

impl<E: ListEntry> BlockTable<E> {
    #[must_use]
    pub const fn new() -> Self {
        Self(Mutex::new(State {
            slots: None,
            swept: 0,
        }))
    }

    fn lock(&self) -> MutexGuard<'_, State<E>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The block to use for `entries`: an equal one of another list if there
    /// is one.
    fn block(&self, entries: Vec<E>) -> Block<E> {
        let mut hasher = DefaultHasher::new();
        hasher.write_usize(entries.len());
        // The first name tells blocks of different places apart; hashing all
        // of them would cost more than it finds.
        hasher.write(entries.first().map_or(&[], ListEntry::path));
        for entry in &entries {
            entry.differs_by(&mut hasher);
        }
        let hash = hasher.finish();
        let listed = self
            .lock()
            .slots
            .as_ref()
            .and_then(|slots| slots.get(&hash)?.block.upgrade());
        if let Some(listed) = listed {
            // Different blocks with one hash are rare. The later one stays
            // with its list, unlisted.
            return if **listed == *entries {
                listed
            } else {
                Arc::new(entries.into_boxed_slice())
            };
        }
        let block = Arc::new(entries.into_boxed_slice());
        let slot = Slot {
            block: Arc::downgrade(&block),
            bytes: block_bytes(&block, &mut Seen::new()),
        };
        let mut state = self.lock();
        state.sweep_when_due();
        state.slots.get_or_insert_default().insert(hash, slot);
        block
    }

    /// What the blocks in use take, each counted once. Never waits: `None`
    /// while another thread uses the table.
    pub fn memory(&self) -> Option<BlocksMemory> {
        let state = match self.0.try_lock() {
            Ok(state) => state,
            Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
            Err(TryLockError::WouldBlock) => return None,
        };
        let Some(slots) = &state.slots else {
            return Some(BlocksMemory::default());
        };
        let table = hash_table_bytes(slots.capacity(), size_of::<(u64, Slot<E>)>());
        let used = slots.values().filter(|slot| slot.block.strong_count() > 0);
        Some(used.fold(
            BlocksMemory {
                blocks: 0,
                bytes: table,
            },
            |sum, slot| BlocksMemory {
                blocks: sum.blocks + 1,
                bytes: sum.bytes + slot.bytes,
            },
        ))
    }
}

impl<E> State<E> {
    /// The slots whose block is gone are cleared before there are more of them
    /// than of the others.
    fn sweep_when_due(&mut self) {
        let Some(slots) = &mut self.slots else {
            return;
        };
        if slots.len() >= 2 * self.swept.max(SWEEP_FLOOR) {
            slots.retain(|_, slot| slot.block.strong_count() > 0);
            self.swept = slots.len();
            slots.shrink_to(2 * self.swept.max(SWEEP_FLOOR));
        }
    }
}

fn block_bytes<E: HeapBytes>(block: &Block<E>, seen: &mut Seen) -> usize {
    let entries: &[E] = block;
    COUNTS
        + size_of::<Box<[E]>>()
        + size_of_val(entries)
        + entries
            .iter()
            .map(|entry| entry.heap_bytes(seen))
            .sum::<usize>()
}

/// A list in path order, whose blocks equal lists of the process share.
#[derive(Debug)]
pub struct SharedList<E> {
    /// Each block with the position of its first entry.
    blocks: Box<[(u32, Block<E>)]>,
    len: usize,
}

impl<E> Clone for SharedList<E> {
    fn clone(&self) -> Self {
        Self {
            blocks: self.blocks.clone(),
            len: self.len,
        }
    }
}

impl<E> Default for SharedList<E> {
    fn default() -> Self {
        Self {
            blocks: Box::default(),
            len: 0,
        }
    }
}

impl<E: ListEntry> SharedList<E> {
    #[must_use]
    pub fn builder(table: &'static BlockTable<E>) -> SharedListBuilder<E> {
        SharedListBuilder {
            table,
            blocks: Vec::new(),
            open: Vec::new(),
            len: 0,
        }
    }

    /// The list of `entries`, which are in path order.
    pub fn of(table: &'static BlockTable<E>, entries: impl IntoIterator<Item = E>) -> Self {
        let mut builder = Self::builder(table);
        for entry in entries {
            builder.push(entry);
        }
        builder.finish()
    }

    /// The position of the file at `path`, or where it would be.
    pub fn position(&self, path: &[u8]) -> Result<usize, usize> {
        let block = self
            .blocks
            .partition_point(|(_, block)| block[0].path() <= path)
            .saturating_sub(1);
        let Some((start, block)) = self.blocks.get(block) else {
            return Err(0);
        };
        let start = *start as usize;
        block
            .binary_search_by(|entry| entry.path().cmp(path))
            .map(|position| start + position)
            .map_err(|position| start + position)
    }

    /// The entry of the file at `path`.
    pub fn find(&self, path: &[u8]) -> Option<&E> {
        self.position(path).ok().map(|position| &self[position])
    }
}

impl<E> SharedList<E> {
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[must_use]
    pub fn get(&self, position: usize) -> Option<&E> {
        let block = self
            .blocks
            .partition_point(|(start, _)| *start as usize <= position)
            .checked_sub(1)?;
        let (start, block) = &self.blocks[block];
        block.get(position - *start as usize)
    }

    #[must_use]
    pub fn iter(&self) -> Iter<'_, E> {
        Iter {
            blocks: self.blocks.iter(),
            entries: [].iter(),
            left: self.len,
        }
    }

    /// How many of this list's blocks `other` has too.
    #[doc(hidden)]
    pub fn shared_blocks(&self, other: &Self) -> (usize, usize) {
        let shared = self.blocks.iter().filter(|(_, block)| {
            other
                .blocks
                .iter()
                .any(|(_, theirs)| Arc::ptr_eq(block, theirs))
        });
        (shared.count(), self.blocks.len())
    }
}

impl<E> std::ops::Index<usize> for SharedList<E> {
    type Output = E;

    fn index(&self, position: usize) -> &E {
        self.get(position).unwrap_or_else(|| {
            panic!("position {position} of a list of {} files", self.len);
        })
    }
}

impl<'l, E> IntoIterator for &'l SharedList<E> {
    type Item = &'l E;
    type IntoIter = Iter<'l, E>;

    fn into_iter(self) -> Iter<'l, E> {
        self.iter()
    }
}

/// The entries of a [`SharedList`], in order.
#[derive(Debug)]
pub struct Iter<'l, E> {
    blocks: std::slice::Iter<'l, (u32, Block<E>)>,
    entries: std::slice::Iter<'l, E>,
    left: usize,
}

impl<'l, E> Iterator for Iter<'l, E> {
    type Item = &'l E;

    fn next(&mut self) -> Option<&'l E> {
        loop {
            if let Some(entry) = self.entries.next() {
                self.left -= 1;
                return Some(entry);
            }
            self.entries = self.blocks.next()?.1.iter();
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.left, Some(self.left))
    }
}

impl<E> ExactSizeIterator for Iter<'_, E> {}

/// Makes a [`SharedList`] from entries given in path order.
#[derive(Debug)]
pub struct SharedListBuilder<E: 'static> {
    table: &'static BlockTable<E>,
    blocks: Vec<(u32, Block<E>)>,
    open: Vec<E>,
    len: usize,
}

impl<E: ListEntry> SharedListBuilder<E> {
    /// # Panics
    ///
    /// When the list would hold 2^32 files.
    pub fn push(&mut self, entry: E) {
        debug_assert!(
            self.open
                .last()
                .or_else(|| self.blocks.last()?.1.last())
                .is_none_or(|last| last.path().cmp(entry.path()) == Ordering::Less)
        );
        let ends = ends_block(entry.path());
        self.open.push(entry);
        if ends {
            self.end_block();
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.len + self.open.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    fn end_block(&mut self) {
        let entries = std::mem::take(&mut self.open);
        let start = u32::try_from(self.len).expect("a list of fewer than 2^32 files");
        self.len += entries.len();
        self.blocks.push((start, self.table.block(entries)));
    }

    #[must_use]
    pub fn finish(mut self) -> SharedList<E> {
        if !self.open.is_empty() {
            self.end_block();
        }
        SharedList {
            blocks: self.blocks.into_boxed_slice(),
            len: self.len,
        }
    }
}

/// A walk that leaves out what the process counts once counts only where the
/// blocks are.
impl<E: HeapBytes> HeapBytes for SharedList<E> {
    fn heap_bytes(&self, seen: &mut Seen) -> usize {
        let own = size_of_val::<[_]>(&self.blocks);
        if seen.leaves_out_process_shared() {
            return own;
        }
        let blocks = self.blocks.iter().map(|(_, block)| {
            if seen.first(Arc::as_ptr(block)) {
                block_bytes(block, seen)
            } else {
                0
            }
        });
        own + blocks.sum::<usize>()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::names::PathName;
    use std::hash::Hash;

    #[derive(Clone, PartialEq, Debug)]
    struct File {
        path: PathName,
        content: u32,
        note: String,
    }

    crate::heap_bytes_of_fields!(File {
        path,
        content,
        note
    });

    impl ListEntry for File {
        fn path(&self) -> &[u8] {
            &self.path
        }

        fn differs_by(&self, state: &mut DefaultHasher) {
            self.content.hash(state);
        }
    }

    fn file(index: usize, content: u32) -> File {
        File {
            path: format!("src/part_{:02}/file_{index:05}.rs", index % 37)
                .as_str()
                .into(),
            content,
            note: String::new(),
        }
    }

    fn files(count: usize) -> Vec<File> {
        let mut files = (0..count).map(|index| file(index, 7)).collect::<Vec<_>>();
        files.sort_by(|a, b| a.path.cmp(&b.path));
        files
    }

    fn assert_is(list: &SharedList<File>, files: &[File]) {
        assert_eq!(list.len(), files.len());
        assert_eq!(list.iter().len(), files.len());
        assert!(list.iter().eq(files));
        for (position, file) in files.iter().enumerate() {
            assert_eq!(&list[position], file);
            assert_eq!(list.position(&file.path), Ok(position));
            let mut after = file.path.to_vec();
            after.push(0);
            assert_eq!(list.position(&after), Err(position + 1));
            assert!(list.find(&after).is_none());
        }
        assert_eq!(list.position(b""), Err(0));
        assert!(list.get(files.len()).is_none());
    }

    #[test]
    fn a_list_reads_as_the_entries_it_was_made_of() {
        static TABLE: BlockTable<File> = BlockTable::new();
        for count in [0, 1, 2, 63, 64, 65, 1_000] {
            let files = files(count);
            assert_is(&SharedList::of(&TABLE, files.iter().cloned()), &files);
        }
    }

    #[test]
    fn a_change_leaves_every_other_block_shared() {
        static TABLE: BlockTable<File> = BlockTable::new();
        let files = files(5_000);
        let list = |files: &[File]| SharedList::of(&TABLE, files.iter().cloned());
        let first = list(&files);
        let (_, blocks) = first.shared_blocks(&first);
        assert!((50..120).contains(&blocks), "{blocks} blocks");
        assert_eq!(first.shared_blocks(&list(&files)).0, blocks);

        let mut changed = files.clone();
        changed[1_234].content = 8;
        let changed_list = list(&changed);
        assert_is(&changed_list, &changed);
        assert_eq!(first.shared_blocks(&changed_list).0, blocks - 1);
        // The first list still is what it was.
        assert_is(&first, &files);

        // An added file can also cut the block it lands in, and a removed one
        // can join two. No block after it moves.
        let mut added = files.clone();
        added.insert(
            10,
            File {
                path: [&*files[9].path, b"x"].concat().into(),
                ..file(0, 7)
            },
        );
        let added_list = list(&added);
        assert_is(&added_list, &added);
        assert!(first.shared_blocks(&added_list).0 >= blocks - 1);
        let mut removed = files.clone();
        removed.remove(10);
        let removed_list = list(&removed);
        assert_is(&removed_list, &removed);
        assert!(first.shared_blocks(&removed_list).0 >= blocks - 2);
    }

    #[test]
    fn blocks_that_only_look_alike_stay_apart() {
        static TABLE: BlockTable<File> = BlockTable::new();
        let files = files(200);
        let first = SharedList::of(&TABLE, files.iter().cloned());
        // The hash leaves the note out.
        let mut other = files.clone();
        for file in &mut other {
            file.note = "another".to_string();
        }
        let second = SharedList::of(&TABLE, other.iter().cloned());
        assert_is(&first, &files);
        assert_is(&second, &other);
        assert_eq!(first.shared_blocks(&second).0, 0);
    }

    #[test]
    fn a_block_goes_with_its_last_list_and_is_counted_once() {
        static TABLE: BlockTable<File> = BlockTable::new();
        let files = files(2_000);
        let first = SharedList::of(&TABLE, files.iter().cloned());
        let one = TABLE.memory().unwrap();
        let second = SharedList::of(&TABLE, files.iter().cloned());
        assert_eq!(TABLE.memory().unwrap(), one);
        let own = first.heap_bytes(&mut Seen::new().leaving_out_process_shared());
        let all = first.heap_bytes(&mut Seen::new());
        assert!(own < all / 20, "{own} of {all} bytes");
        drop(first);
        assert_eq!(TABLE.memory().unwrap(), one);
        drop(second);
        assert_eq!(TABLE.memory().unwrap().blocks, 0);

        for content in 0..200 {
            let mut files = files.clone();
            for file in &mut files {
                file.content = content;
            }
            drop(SharedList::of(&TABLE, files));
        }
        let slots = TABLE.lock().slots.as_ref().unwrap().len();
        assert!(slots <= 2 * SWEEP_FLOOR, "{slots} slots");
    }
}

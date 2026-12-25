//! The files of a checkout that a meaning search covers, with their members.
//!
//! Every open checkout keeps this list, so it holds nothing that differs
//! between two worktrees with the same file, and equal parts of it are held
//! once (see [`SharedList`]). What a search needs beyond it, every member's
//! place in one sorted list of vectors, is different in every worktree. It is
//! worked out from the list when a search asks for it, and only the ones used
//! last are kept.

use std::hash::{DefaultHasher, Hash};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, TryLockError};

use aft_store::cache::ByteLru;
use aft_store::heap::{HeapBytes, Seen};
use aft_store::ids::ContentKey;
use aft_store::names::PathName;
use aft_store::shared_list::{BlockTable, BlocksMemory, ListEntry, SharedList};
use aft_store::vector::{Member, MemberSet};

/// One file whose chunks a search may return.
#[derive(Clone, PartialEq)]
pub(super) struct SearchFile {
    pub(super) path: PathName,
    pub(super) content: ContentKey,
    /// The position of the segment holding its chunk map.
    pub(super) holder: u32,
    /// Its chunks with a vector, in order.
    pub(super) members: Box<[Member]>,
    /// The chunks its members are, as positions in its chunk map. `None` when
    /// every chunk has a vector: its members are all its chunks then.
    pub(super) chunks: Option<Box<[u32]>>,
}

impl SearchFile {
    /// Every chunk of the file has a vector.
    pub(super) fn embedded(&self) -> bool {
        self.chunks.is_none()
    }

    /// The position in the file's chunk map of the chunk that is its
    /// `member`-th member.
    pub(super) fn chunk_of(&self, member: usize) -> usize {
        self.chunks
            .as_ref()
            .map_or(member, |chunks| chunks[member] as usize)
    }
}

aft_store::heap_bytes_of_fields!(SearchFile {
    path,
    content,
    holder,
    members,
    chunks,
});

impl ListEntry for SearchFile {
    fn path(&self) -> &[u8] {
        &self.path
    }

    fn differs_by(&self, state: &mut DefaultHasher) {
        self.content.hash(state);
        self.holder.hash(state);
        // The same content can have another vector for a chunk after a merge
        // of segments.
        self.members.len().hash(state);
        self.members.first().map(|member| member.unit).hash(state);
    }
}

pub(super) static FILES: BlockTable<SearchFile> = BlockTable::new();

/// Which of a view's files a search kept, and their members prepared for it.
pub(super) struct Prepared {
    pub(super) included: Vec<bool>,
    pub(super) set: MemberSet,
}

aft_store::heap_bytes_of_fields!(Prepared { included, set });

/// What the prepared members of all checkouts may take together. AFT's own
/// checkout needs about 0.4 MiB, and one that has to be worked out again costs
/// its search a few milliseconds.
const PREPARED_BYTES: usize = 16 << 20;

static PREPARED: Mutex<Option<ByteLru<u64, Arc<Prepared>>>> = Mutex::new(None);

fn prepared() -> MutexGuard<'static, Option<ByteLru<u64, Arc<Prepared>>>> {
    PREPARED.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The place of one view's prepared members among those of all checkouts:
/// the ones for the files its last search kept, since searches mostly ask for
/// the same files (aft_search leaves tests out unless asked).
pub(super) struct PreparedSlot(u64);

impl PreparedSlot {
    pub(super) fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        Self(NEXT.fetch_add(1, Relaxed))
    }

    /// The members of `files` that `included` keeps, as the last search with
    /// this slot left them or prepared now, and whether they were prepared
    /// now.
    pub(super) fn members<Error>(
        &self,
        files: &SharedList<SearchFile>,
        included: Vec<bool>,
        prepare: impl FnOnce(&[Member]) -> Result<MemberSet, Error>,
    ) -> Result<(Arc<Prepared>, bool), Error> {
        debug_assert_eq!(files.len(), included.len());
        if let Some(kept) = prepared().as_mut().and_then(|kept| kept.get(&self.0)) {
            if kept.included == included {
                return Ok((Arc::clone(kept), false));
            }
        }
        let members = files
            .iter()
            .zip(&included)
            .filter(|(_, kept)| **kept)
            .flat_map(|(file, _)| &file.members)
            .copied()
            .collect::<Vec<_>>();
        let made = Arc::new(Prepared {
            included,
            set: prepare(&members)?,
        });
        let bytes = aft_store::heap::heap_bytes_of(&made);
        let mut slots = prepared();
        let kept = slots.get_or_insert_with(|| ByteLru::new(PREPARED_BYTES));
        kept.remove(&self.0);
        kept.insert(self.0, Arc::clone(&made), bytes, |_| {});
        Ok((made, true))
    }
}

impl Drop for PreparedSlot {
    fn drop(&mut self) {
        // Freed after the lock is released.
        let _freed = prepared()
            .as_mut()
            .and_then(|kept| kept.remove_value(&self.0));
    }
}

impl HeapBytes for PreparedSlot {
    /// The process counts the prepared members once, for all checkouts.
    fn heap_bytes(&self, _seen: &mut Seen) -> usize {
        0
    }
}

/// What the files' shared blocks and the prepared members take. `None` while
/// another thread uses either.
pub(in crate::data_layer) fn memory() -> Option<(BlocksMemory, usize)> {
    let prepared = match PREPARED.try_lock() {
        Ok(kept) => kept.as_ref().map_or(0, |kept| kept.stats().0),
        Err(TryLockError::Poisoned(poisoned)) => {
            let kept = poisoned.into_inner();
            kept.as_ref().map_or(0, |kept| kept.stats().0)
        }
        Err(TryLockError::WouldBlock) => return None,
    };
    Some((FILES.memory()?, prepared))
}

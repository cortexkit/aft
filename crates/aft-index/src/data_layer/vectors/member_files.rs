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
use aft_store::ids::{ContentKey, SegmentId};
use aft_store::names::PathName;
use aft_store::shared_list::{BlockTable, BlocksMemory, ListEntry, SharedList};
use aft_store::vector::{Member, MemberSet, UnitRef, VectorIndex};

/// A file's members. Their segments are named by id: checkouts read different
/// sets of segments, so a segment's position is another one in each.
#[derive(Clone, PartialEq, Debug)]
pub(super) enum FileMembers {
    /// All in one segment, as most files' are: each member's ordinal there,
    /// with the top bit set when the member is exported.
    Together(SegmentId, Box<[u32]>),
    Spread(Box<[(SegmentId, u32, bool)]>),
}

const EXPORTED: u32 = 1 << 31;

impl FileMembers {
    /// `members`, which name their segments by position in `index`.
    pub(super) fn new(index: &VectorIndex<'_>, members: &[Member]) -> Self {
        let id = |member: &Member| index.segments()[member.unit.segment as usize].id();
        if let Some(first) = members.first() {
            let segment = first.unit.segment;
            let together = members
                .iter()
                .all(|member| member.unit.segment == segment && member.unit.ordinal < EXPORTED);
            if together {
                let packed = members
                    .iter()
                    .map(|member| member.unit.ordinal | if member.exported { EXPORTED } else { 0 });
                return Self::Together(id(first), packed.collect());
            }
        }
        let spread = members
            .iter()
            .map(|member| (id(member), member.unit.ordinal, member.exported));
        Self::Spread(spread.collect())
    }

    pub(super) fn len(&self) -> usize {
        match self {
            Self::Together(_, members) => members.len(),
            Self::Spread(members) => members.len(),
        }
    }

    /// Adds the members to `list` as `index` names them.
    pub(super) fn add_to(&self, index: &VectorIndex<'_>, list: &mut Vec<Member>) {
        match self {
            Self::Together(segment, members) => {
                let segment = position_of(index, *segment);
                list.extend(members.iter().map(|packed| Member {
                    unit: UnitRef {
                        segment,
                        ordinal: packed & !EXPORTED,
                    },
                    exported: packed & EXPORTED != 0,
                }));
            }
            Self::Spread(members) => {
                list.extend(members.iter().map(|(segment, ordinal, exported)| Member {
                    unit: UnitRef {
                        segment: position_of(index, *segment),
                        ordinal: *ordinal,
                    },
                    exported: *exported,
                }));
            }
        }
    }
}

impl HeapBytes for FileMembers {
    fn heap_bytes(&self, _seen: &mut Seen) -> usize {
        match self {
            Self::Together(_, members) => size_of_val::<[_]>(members),
            Self::Spread(members) => size_of_val::<[_]>(members),
        }
    }
}

/// Where `index` has the segment `id`. A list is only used with the vectors it
/// was made for, so the segment is there.
pub(super) fn position_of(index: &VectorIndex<'_>, id: SegmentId) -> u32 {
    let position = index
        .segments()
        .iter()
        .position(|segment| segment.id() == id);
    let position = position.expect("a listed segment is one of the index's");
    u32::try_from(position).expect("an index holds below 2^32 segments")
}

/// One file whose chunks a search may return.
#[derive(Clone, PartialEq)]
pub(super) struct SearchFile {
    pub(super) path: PathName,
    pub(super) content: ContentKey,
    /// The segment holding its chunk map.
    pub(super) holder: SegmentId,
    /// Its chunks with a vector, in order.
    pub(super) members: FileMembers,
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
        match &self.members {
            FileMembers::Together(segment, members) => (segment, members.first()).hash(state),
            FileMembers::Spread(members) => members.first().hash(state),
        }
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
        prepare: impl FnOnce(&mut dyn Iterator<Item = &SearchFile>) -> Result<MemberSet, Error>,
    ) -> Result<(Arc<Prepared>, bool), Error> {
        debug_assert_eq!(files.len(), included.len());
        if let Some(kept) = prepared().as_mut().and_then(|kept| kept.get(&self.0)) {
            if kept.included == included {
                return Ok((Arc::clone(kept), false));
            }
        }
        let mut kept = files
            .iter()
            .zip(&included)
            .filter_map(|(file, kept)| kept.then_some(file));
        let set = prepare(&mut kept)?;
        drop(kept);
        let made = Arc::new(Prepared { included, set });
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

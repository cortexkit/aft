//! What meaning search finds a model's stored vectors by, held once for every
//! checkout that reads the same segments.
//!
//! Checkouts of one repository read their vectors from the same segments, and
//! what opening those gives (each vector's place by its text, each chunk
//! map's place by its file) follows from the segments alone: they never
//! change, and their ids are never used again. So the first checkout to read
//! a set of segments lists the result here, and another that reads the same
//! set takes it instead of building its own. Nothing here keeps it alive: it
//! goes with the last checkout that uses it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, TryLockError, Weak};

use aft_store::heap::{heap_bytes_of, COUNTS};
use aft_store::ids::SegmentId;
use aft_store::segment::Segment;
use aft_store::vector::{ChunkMapKey, ModelId, ModelIdentity, SharedVectorIndex};

use super::store_error;
use crate::data_layer::checkout::DataError;
use crate::memory::MemoryEstimate;

/// One model's vectors in one set of segments.
#[derive(Default)]
pub(super) struct StoredVectors {
    /// The vectors; `None` when the segments hold none, nor chunk maps.
    pub(super) shared: Option<Arc<SharedVectorIndex>>,
    /// Each chunk map's newest holder: a position in the index's segments.
    pub(super) maps: HashMap<ChunkMapKey, u32>,
    /// The segments with vectors of the model, by id.
    pub(super) open: HashMap<SegmentId, Arc<Segment>>,
    bytes: usize,
}

impl StoredVectors {
    /// The vectors of `model` in `segments` of the family in `family`, oldest
    /// first. `previous` lends what it read of a segment it shares with them.
    pub(super) fn of(
        family: &Path,
        model: &ModelIdentity,
        segments: &[Arc<Segment>],
        previous: &Self,
    ) -> Result<Arc<Self>, DataError> {
        let key = |ids| Key {
            family: family.to_path_buf(),
            model: model.id(),
            segments: ids,
        };
        let asked = key(segments.iter().map(|segment| segment.id()).collect());
        if let Some(known) = lock().get(&asked, segments) {
            return Ok(known);
        }
        // Built without the lock, since it reads the segments. Two checkouts
        // that read the same ones at once both build, and the second takes
        // the first one's.
        let built = Arc::new(Self::build(model, segments, previous)?);
        // Later readers may already have left out the segments that turned
        // out to hold another model's vectors.
        let own = key(segments
            .iter()
            .map(|segment| segment.id())
            .filter(|id| built.open.contains_key(id))
            .collect());
        let mut known = lock();
        let built = known.get(&own, segments).unwrap_or(built);
        known.list(asked, &built);
        known.list(own, &built);
        Ok(built)
    }

    fn build(
        model: &ModelIdentity,
        segments: &[Arc<Segment>],
        previous: &Self,
    ) -> Result<Self, DataError> {
        let shared = match &previous.shared {
            Some(shared) => shared.rebuild(segments.iter().cloned()),
            None => SharedVectorIndex::build(segments.iter().cloned(), model),
        }
        .map_err(store_error)?;
        let open = shared
            .segments()
            .map(|segment| (segment.id(), Arc::clone(segment)))
            .collect();
        let mut maps = HashMap::new();
        for (position, segment) in shared.index().segments().iter().enumerate() {
            let position = u32::try_from(position).map_err(store_error)?;
            // Later segments are newer: their maps replace older ones.
            for key in segment.chunk_map_keys().map_err(store_error)? {
                maps.insert(key, position);
            }
        }
        let mut stored = Self {
            shared: (shared.vectors() > 0 || !maps.is_empty()).then(|| Arc::new(shared)),
            maps,
            open,
            bytes: 0,
        };
        stored.bytes = COUNTS
            + size_of::<Self>()
            + heap_bytes_of(&stored.shared)
            + heap_bytes_of(&stored.maps)
            + heap_bytes_of(&stored.open);
        Ok(stored)
    }

    /// What this holds in memory, without the vectors themselves: those are
    /// read through the block cache.
    pub(super) const fn bytes(&self) -> usize {
        self.bytes
    }
}

#[derive(PartialEq, Eq, Hash)]
struct Key {
    family: PathBuf,
    model: ModelId,
    segments: Vec<SegmentId>,
}

/// The sets some checkout reads now, and those whose last reader is gone
/// until the next one is listed.
#[derive(Default)]
struct Known(HashMap<Key, Weak<StoredVectors>>);

static KNOWN: LazyLock<Mutex<Known>> = LazyLock::new(Mutex::default);

fn lock() -> std::sync::MutexGuard<'static, Known> {
    KNOWN.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Known {
    /// The set listed under `key`, when it reads these very open `segments`.
    /// The same files opened through another block cache are other segments.
    fn get(&self, key: &Key, segments: &[Arc<Segment>]) -> Option<Arc<StoredVectors>> {
        let stored = self.0.get(key)?.upgrade()?;
        segments
            .iter()
            .filter_map(|segment| Some((segment, stored.open.get(&segment.id())?)))
            .all(|(asked, held)| Arc::ptr_eq(asked, held))
            .then_some(stored)
    }

    fn list(&mut self, key: Key, stored: &Arc<StoredVectors>) {
        self.0.retain(|_, stored| stored.strong_count() > 0);
        self.0.insert(key, Arc::downgrade(stored));
    }
}

/// What the process holds of these, for the memory census. Never waits.
pub(in crate::data_layer) fn memory() -> MemoryEstimate {
    let known = match KNOWN.try_lock() {
        Ok(known) => known,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
        Err(TryLockError::WouldBlock) => return MemoryEstimate::busy(),
    };
    // A set can be listed under two keys.
    let mut sets = HashMap::new();
    for stored in known.0.values().filter_map(Weak::upgrade) {
        sets.insert(Arc::as_ptr(&stored), stored);
    }
    drop(known);
    let total = |of: fn(&StoredVectors) -> usize| sets.values().map(|stored| of(stored)).sum();
    let bytes: usize = total(StoredVectors::bytes);
    MemoryEstimate::estimated(u64::try_from(bytes).unwrap_or(u64::MAX))
        .count("entries", sets.len())
        .count("chunk_maps", total(|stored| stored.maps.len()))
        .count(
            "vectors",
            total(|stored| stored.shared.as_ref().map_or(0, |shared| shared.vectors())),
        )
}

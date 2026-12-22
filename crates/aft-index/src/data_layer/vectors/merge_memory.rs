//! What a rejected merge measured, so the next fill can tell that another
//! attempt would be rejected too.
//!
//! How many bytes of a segment readers still use is only known after reading
//! every checkout's state and every chunk map it reaches, which a merge does
//! while it holds the store's writer. When nothing fits the copy budget, that
//! figure is kept for each segment and the next fill repeats the choice on it
//! first, without the writer.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use aft_store::ids::SegmentId;
use aft_store::vector::ModelId;

/// How long figures are used. Segments never change, but checkouts that go
/// away or move on leave fewer bytes in use, so a merge that did not fit may
/// fit later. This bounds how long that goes unnoticed.
const KEEP_MS: u64 = 60 * 60 * 1000;

/// Bytes still in use, by segment, as one attempt measured them.
pub(super) type LiveBytes = HashMap<SegmentId, usize>;

struct Measured {
    at_ms: u64,
    live: Arc<LiveBytes>,
}

/// Every checkout of a repository merges the same segments, so all of them
/// share one entry for each of the repository's models.
type Key = (PathBuf, ModelId);

fn measured() -> &'static Mutex<HashMap<Key, Measured>> {
    static MEASURED: OnceLock<Mutex<HashMap<Key, Measured>>> = OnceLock::new();
    MEASURED.get_or_init(Mutex::default)
}

fn current(at_ms: u64, now_ms: u64) -> bool {
    // A clock set back makes the age unknown, which counts as too old.
    now_ms.checked_sub(at_ms).is_some_and(|age| age < KEEP_MS)
}

/// Keeps what an attempt that merged nothing measured.
pub(super) fn remember(family: &Path, model: ModelId, now_ms: u64, live: LiveBytes) {
    let mut measured = measured()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    measured.retain(|_, entry| current(entry.at_ms, now_ms));
    measured.insert(
        (family.to_path_buf(), model),
        Measured {
            at_ms: now_ms,
            live: Arc::new(live),
        },
    );
}

/// What the last rejected attempt measured, unless that is too long ago.
pub(super) fn recall(family: &Path, model: ModelId, now_ms: u64) -> Option<Arc<LiveBytes>> {
    measured()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&(family.to_path_buf(), model))
        .filter(|entry| current(entry.at_ms, now_ms))
        .map(|entry| Arc::clone(&entry.live))
}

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
#[cfg(not(test))]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex, MutexGuard};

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

/// The entries still current at `now_ms`; older ones are dropped here, also
/// those of repositories nobody asks about any more.
fn measured(now_ms: u64) -> MutexGuard<'static, HashMap<Key, Measured>> {
    #[cfg(not(test))]
    let measured = {
        static MEASURED: OnceLock<Mutex<HashMap<Key, Measured>>> = OnceLock::new();
        MEASURED.get_or_init(Mutex::default)
    };
    // Each test sets its own clock, which must not expire another test's entries.
    #[cfg(test)]
    let measured = {
        thread_local! {
            static MEASURED: &'static Mutex<HashMap<Key, Measured>> = Box::leak(Box::default());
        }
        MEASURED.with(|measured| *measured)
    };
    let mut measured = measured
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    measured.retain(|_, entry| current(entry.at_ms, now_ms));
    measured
}

fn current(at_ms: u64, now_ms: u64) -> bool {
    // A clock set back makes the age unknown, which counts as too old.
    now_ms.checked_sub(at_ms).is_some_and(|age| age < KEEP_MS)
}

/// Keeps what an attempt that merged nothing measured.
pub(super) fn remember(family: &Path, model: ModelId, now_ms: u64, live: LiveBytes) {
    measured(now_ms).insert(
        (family.to_path_buf(), model),
        Measured {
            at_ms: now_ms,
            live: Arc::new(live),
        },
    );
}

/// What the last rejected attempt measured, unless that is too long ago.
pub(super) fn recall(family: &Path, model: ModelId, now_ms: u64) -> Option<Arc<LiveBytes>> {
    measured(now_ms)
        .get(&(family.to_path_buf(), model))
        .map(|entry| Arc::clone(&entry.live))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_lookup_drops_every_expired_entry_and_keeps_the_others() {
        let model = aft_store::vector::ModelIdentity {
            name: "test".into(),
            revision: "1".into(),
            dimensions: 2,
            normalized: false,
            text_template: 1,
            chunk_template: 1,
        }
        .id();
        let [old, newer, other] = ["old", "newer", "other"].map(Path::new);
        remember(old, model, 0, LiveBytes::new());
        remember(newer, model, 1, LiveBytes::new());
        assert!(recall(other, model, KEEP_MS).is_none());
        // A clock before the expiry shows what the map holds without dropping
        // anything itself.
        let held = measured(1);
        assert!(!held.contains_key(&(old.to_path_buf(), model)));
        assert!(held.contains_key(&(newer.to_path_buf(), model)));
    }
}

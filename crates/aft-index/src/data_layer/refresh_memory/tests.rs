//! The refresh ceiling counts the refresh's own allocations, not the rest of
//! the process.

use super::{RefreshMemory, RefreshStop};
use std::sync::mpsc;

const CEILING: u64 = 32 << 20;
const HELD: usize = 128 << 20;

fn ceiling_hit(guard: &RefreshMemory) -> bool {
    matches!(guard.check(), Err(RefreshStop::Memory(_)))
}

/// Holds `HELD` bytes of written (so resident) memory on another thread
/// until the returned sender is dropped or sent to.
fn hold_elsewhere() -> (mpsc::Sender<()>, std::thread::JoinHandle<()>) {
    let (held, ready) = mpsc::channel();
    let (release, released) = mpsc::channel::<()>();
    let holder = std::thread::spawn(move || {
        let bytes = vec![1u8; HELD];
        std::hint::black_box(&bytes);
        held.send(()).unwrap();
        let _ = released.recv();
        drop(bytes);
    });
    ready.recv().unwrap();
    (release, holder)
}

#[test]
fn memory_other_threads_allocate_meanwhile_does_not_count_against_a_refresh() {
    let guard = RefreshMemory::new(CEILING);
    let _metered = guard.enter();
    let (release, holder) = hold_elsewhere();
    let hit = ceiling_hit(&guard);
    drop(release);
    holder.join().unwrap();
    assert!(
        !hit,
        "a refresh that allocated nothing hit its ceiling: growth={:?}",
        guard.peak_growth()
    );
}

#[test]
fn a_refresh_counts_what_it_and_its_pool_tasks_allocate() {
    let guard = RefreshMemory::new(CEILING);
    let metered = guard.enter();
    let own = vec![1u8; HELD];
    std::hint::black_box(&own);
    assert!(
        ceiling_hit(&guard),
        "the refresh's own allocation went unseen"
    );
    drop(own);
    drop(metered);

    let guard = RefreshMemory::new(CEILING);
    let _metered = guard.enter();
    let carry = crate::alloc_trace::carry();
    let task = std::thread::spawn(move || {
        let _task = carry.enter();
        let bytes = vec![1u8; HELD];
        std::hint::black_box(&bytes);
        // Handed back to the refresh, as a task's result is.
        bytes
    });
    let handed_back = task.join().unwrap();
    let hit = ceiling_hit(&guard);
    drop(handed_back);
    assert!(hit, "a pool task's allocation for the refresh went unseen");
}

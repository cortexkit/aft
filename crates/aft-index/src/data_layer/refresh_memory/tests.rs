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
fn allocations_on_other_threads_meanwhile_do_not_count_against_a_refresh() {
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

    // The refresh's resolver work runs on a rayon pool, entered and carried
    // into each task the way the refresh does it.
    use rayon::prelude::*;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(4)
        .build()
        .unwrap();
    let guard = RefreshMemory::new(CEILING);
    let _metered = guard.enter();
    let handed_back = crate::alloc_trace::install(&pool, || {
        let carry = crate::alloc_trace::carry();
        (0..8)
            .into_par_iter()
            .map(|_| {
                let _task = carry.enter();
                let bytes = vec![1u8; HELD / 8];
                std::hint::black_box(&bytes);
                // Kept and handed back to the refresh, as a task's result is.
                bytes
            })
            .collect::<Vec<_>>()
    });
    let hit = ceiling_hit(&guard);
    drop(handed_back);
    assert!(
        hit,
        "the pool tasks' allocations for the refresh went unseen"
    );
}

#[test]
fn a_refresh_counts_net_bytes_so_freeing_cached_data_is_not_charged() {
    // Data cached before the refresh started, which the refresh replaces.
    let cached = vec![1u8; HELD];
    std::hint::black_box(&cached);
    let guard = RefreshMemory::new(CEILING);
    let _metered = guard.enter();
    drop(cached);
    let replacement = vec![1u8; HELD / 2];
    std::hint::black_box(&replacement);
    let scratch = vec![1u8; HELD];
    std::hint::black_box(&scratch);
    drop(scratch);
    assert!(
        !ceiling_hit(&guard),
        "a refresh that replaced cached data with less was charged: growth={:?}",
        guard.peak_growth()
    );
    assert_eq!(guard.peak_growth(), Some(0));
}

//! Heap meters: the bytes one operation allocated, apart from everything else
//! the process does at the same time.
//!
//! A label (see the parent module) sums every operation of one kind across
//! the process, so two call-graph refreshes running at once share one count,
//! and the process footprint counts every thread. A meter counts one
//! operation alone. Its owner takes a free slot with [`Meter::take`], enters
//! it on the thread that runs the operation, and pool tasks carry it there
//! like a label (see [`super::Carry`]). The meter then reads the net bytes
//! that those threads allocated and freed while it was entered.
//!
//! Like labels, a meter sees only Rust heap allocations that pass through
//! the global allocator, and only once that allocator reports to it (the
//! `aft` binary's tracing allocator and the test counting allocator do).
//! [`Meter::take`] returns `None` before then, and when every slot is taken,
//! so callers keep a fallback.

use std::cell::Cell;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicIsize, Ordering};

use super::FLUSH_QUANTUM_BYTES;

/// Slot ids are one byte; id 0 means "no meter", so 255 meters can be open
/// at once.
const SLOTS: usize = 256;

struct Slot {
    /// Net bytes allocated minus freed under the meter, apart from what each
    /// thread has not handed over yet (less than [`FLUSH_QUANTUM_BYTES`]).
    live: AtomicIsize,
    taken: AtomicBool,
}

static TABLE: [Slot; SLOTS] = [const {
    Slot {
        live: AtomicIsize::new(0),
        taken: AtomicBool::new(false),
    }
}; SLOTS];

/// Set by the first allocation the global allocator reports here: until
/// then (or ever, with an allocator that does not report) a meter would
/// read zero however much its operation allocated.
static REPORTING: AtomicBool = AtomicBool::new(false);

/// Per-thread meter state. Plain `Cell`s with const initial values and no
/// destructor, so the allocator can read them without allocating, even
/// while the thread's other locals are torn down.
struct ThreadMeter {
    /// The meter new allocations on this thread count toward.
    current: Cell<u8>,
    /// The meter `pending` belongs to.
    pending_id: Cell<u8>,
    /// Net bytes not yet added to `pending_id`'s shared count.
    pending: Cell<isize>,
}

thread_local! {
    static THREAD: ThreadMeter = const {
        ThreadMeter {
            current: Cell::new(0),
            pending_id: Cell::new(0),
            pending: Cell::new(0),
        }
    };
}

/// Called by the global allocator for every allocation (positive) and free
/// (negative). Never allocates or locks.
#[inline(always)]
pub(crate) fn account(delta: isize) {
    if !REPORTING.load(Ordering::Relaxed) {
        REPORTING.store(true, Ordering::Relaxed);
    }
    THREAD.with(|thread| {
        let id = thread.current.get();
        if id != thread.pending_id.get() {
            hand_over(thread);
            thread.pending_id.set(id);
        }
        if id == 0 {
            return;
        }
        let pending = thread.pending.get() + delta;
        if pending >= FLUSH_QUANTUM_BYTES || pending <= -FLUSH_QUANTUM_BYTES {
            thread.pending.set(0);
            TABLE[usize::from(id)]
                .live
                .fetch_add(pending, Ordering::Relaxed);
        } else {
            thread.pending.set(pending);
        }
    });
}

/// Adds this thread's pending bytes to the meter they belong to.
#[cold]
fn hand_over(thread: &ThreadMeter) {
    let owed = thread.pending.replace(0);
    let id = thread.pending_id.get();
    if id != 0 && owed != 0 {
        TABLE[usize::from(id)]
            .live
            .fetch_add(owed, Ordering::Relaxed);
    }
}

/// The meter this thread's allocations count toward; 0 for none.
pub(super) fn current() -> u8 {
    THREAD.with(|thread| thread.current.get())
}

/// Makes `id` this thread's meter and returns the one it replaces. What the
/// thread counted so far goes to its meter first, so a pool task's bytes
/// reach the owner's reading when the task ends rather than at the thread's
/// next allocation.
pub(super) fn switch(id: u8) -> u8 {
    THREAD.with(|thread| {
        hand_over(thread);
        thread.pending_id.set(id);
        thread.current.replace(id)
    })
}

/// One open meter. Dropping it frees its slot.
#[derive(Debug)]
pub struct Meter {
    id: u8,
}

impl Meter {
    /// A free meter starting from zero, or `None` when the global allocator
    /// does not report to meters or every slot is in use.
    pub fn take() -> Option<Meter> {
        if !REPORTING.load(Ordering::Relaxed) {
            return None;
        }
        (1..SLOTS).find_map(|index| {
            let slot = &TABLE[index];
            slot.taken
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .ok()?;
            slot.live.store(0, Ordering::Relaxed);
            Some(Meter { id: index as u8 })
        })
    }

    /// Counts this thread's allocations toward the meter until the guard
    /// drops; pool tasks started meanwhile through a [`super::Carry`] count
    /// toward it too.
    pub fn enter(&self) -> MeterGuard {
        MeterGuard {
            previous: switch(self.id),
            _not_send: PhantomData,
        }
    }

    /// Net bytes allocated under the meter so far, including this thread's
    /// share not yet handed over; zero when it freed more than it allocated.
    pub fn bytes(&self) -> u64 {
        let pending = THREAD.with(|thread| {
            if thread.pending_id.get() == self.id {
                thread.pending.get()
            } else {
                0
            }
        });
        let live = TABLE[usize::from(self.id)].live.load(Ordering::Relaxed) + pending;
        u64::try_from(live).unwrap_or(0)
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        TABLE[usize::from(self.id)]
            .taken
            .store(false, Ordering::Release);
    }
}

/// While alive, this thread's allocations count toward one meter; dropping
/// it restores the meter that was current before.
#[must_use = "the meter counts only while the guard lives"]
pub struct MeterGuard {
    previous: u8,
    _not_send: PhantomData<*const ()>,
}

impl Drop for MeterGuard {
    fn drop(&mut self) {
        switch(self.previous);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_meter_counts_its_threads_and_carried_tasks_only() {
        account(0);
        let meter = Meter::take().expect("a free slot");
        let outside = std::thread::spawn(|| {
            // Not under the meter: must not count.
            for _ in 0..64 {
                account(1 << 20);
            }
        });
        outside.join().unwrap();
        assert_eq!(meter.bytes(), 0);
        {
            let _entered = meter.enter();
            account(3 << 20);
            account(1024);
            // The test allocator may report a few small allocations too.
            let counted = meter.bytes();
            assert!(((3 << 20) + 1024..4 << 20).contains(&counted), "{counted}");
            let carry = crate::alloc_trace::carry();
            std::thread::spawn(move || {
                let _task = carry.enter();
                account(8 << 20);
            })
            .join()
            .unwrap();
        }
        let counted = meter.bytes();
        account(5 << 20);
        assert_eq!(meter.bytes(), counted);
        assert!(
            ((11 << 20) + 1024..12 << 20).contains(&counted),
            "{counted}"
        );
        assert_eq!(current(), 0);
    }
}

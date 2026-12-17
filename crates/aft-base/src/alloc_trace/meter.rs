//! Heap meters: the bytes one operation allocated, apart from everything else
//! the process does at the same time.
//!
//! A label (see the parent module) sums every operation of one kind across
//! the process, so two call-graph refreshes running at once share one count,
//! and the process footprint counts every thread. A meter counts one
//! operation alone. Its owner takes a free slot with [`Meter::take`], enters
//! it on the thread that runs the operation, and pool tasks carry it there
//! exactly as they carry a label (see [`super::Carry`]).
//!
//! A meter reads net bytes: what its threads allocated while it was entered,
//! minus what they freed meanwhile, never below zero. So an operation that
//! frees cached data while it works is not charged for what it replaced.
//! A free is charged to the meter of the thread that frees, so memory the
//! operation allocated and another, unmetered thread frees stays counted
//! (an over-count, never an under-count, while the operation runs); memory
//! someone else allocated and the operation frees lowers its count.
//!
//! Like labels, a meter sees only Rust heap allocations that pass through
//! the global allocator, and only when that allocator reports to it (the
//! `aft` binary's tracing allocator and the test counting allocator do).
//! [`Meter::take`] returns `None` otherwise, and when every slot is taken,
//! so callers keep a fallback.

use std::marker::PhantomData;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};

use super::{ThreadState, FLUSH_QUANTUM_BYTES, THREAD};

/// Slot numbers are one byte; slot 0 means "no meter", so 255 meters can be
/// open at once.
const SLOTS: usize = 256;

/// A slot's word keeps its generation in the high bits and its signed live
/// count in the low bits, so crediting bytes checks the generation and adds
/// them in one atomic step.
const GENERATION_BITS: u32 = 24;
const GENERATION_MASK: u32 = (1 << GENERATION_BITS) - 1;
const LIVE_BITS: u32 = 64 - GENERATION_BITS;
const LIVE_MASK: u64 = (1 << LIVE_BITS) - 1;
/// The live count saturates at about 512 GiB either way.
const LIVE_MAX: i64 = (1 << (LIVE_BITS - 1)) - 1;
const LIVE_MIN: i64 = -(1 << (LIVE_BITS - 1));

/// One meter's identity: its slot and the slot's generation when the meter
/// took it. A guard or [`super::Carry`] can outlive its meter, and a later
/// meter can take the same slot; the generation tells the two apart, so the
/// stale id credits nothing. A stale id would match again only after its
/// slot has been taken 2^24 more times.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct MeterId(u32);

impl MeterId {
    pub(super) const NONE: MeterId = MeterId(0);

    fn new(slot: usize, generation: u32) -> MeterId {
        MeterId(((generation & GENERATION_MASK) << 8) | slot as u32)
    }

    #[inline(always)]
    pub(super) fn is_none(self) -> bool {
        self.0 == 0
    }

    fn slot(self) -> usize {
        (self.0 & 0xff) as usize
    }

    fn generation(self) -> u32 {
        self.0 >> 8
    }
}

struct Slot {
    /// The slot's generation and the net bytes allocated minus freed under
    /// its current meter, apart from what each thread has not handed over
    /// yet (less than [`FLUSH_QUANTUM_BYTES`]); see [`pack`].
    word: AtomicU64,
    taken: AtomicBool,
}

static TABLE: [Slot; SLOTS] = [const {
    Slot {
        word: AtomicU64::new(0),
        taken: AtomicBool::new(false),
    }
}; SLOTS];

fn pack(generation: u32, live: i64) -> u64 {
    (u64::from(generation) << LIVE_BITS) | (live as u64 & LIVE_MASK)
}

fn generation_of(word: u64) -> u32 {
    (word >> LIVE_BITS) as u32
}

fn live_of(word: u64) -> i64 {
    // Shift the live bits to the top and back to sign-extend them.
    ((word << GENERATION_BITS) as i64) >> GENERATION_BITS
}

/// Adds `delta` to the meter `id` names, unless its slot now belongs to a
/// later meter: then the bytes belong to no open meter and count nowhere.
/// Kept out of line: it runs once per [`FLUSH_QUANTUM_BYTES`] of a metered
/// thread's allocations, not on every allocation.
#[cold]
#[inline(never)]
pub(super) fn credit(id: MeterId, delta: isize) {
    let generation = id.generation();
    let word = &TABLE[id.slot()].word;
    let mut previous = word.load(Ordering::Relaxed);
    while generation_of(previous) == generation {
        let live = live_of(previous).saturating_add(delta as i64);
        let next = pack(generation, live.clamp(LIVE_MIN, LIVE_MAX));
        match word.compare_exchange_weak(previous, next, Ordering::Relaxed, Ordering::Relaxed) {
            Ok(_) => return,
            Err(observed) => previous = observed,
        }
    }
}

/// Counts `delta` toward the thread's open meter and returns the bytes the
/// caller must hand to it with [`credit`] (0 when there are none yet). The
/// allocator calls it only when a meter is open; it never allocates or
/// locks. The caller credits after leaving the thread-local access: a call
/// inside that access makes it too large for the compiler to inline into
/// the allocator, which slows every allocation, metered or not.
#[inline(always)]
pub(super) fn account(thread: &ThreadState, delta: isize) -> isize {
    let pending = thread.meter_pending.get() + delta;
    if pending >= FLUSH_QUANTUM_BYTES || pending <= -FLUSH_QUANTUM_BYTES {
        thread.meter_pending.set(0);
        pending
    } else {
        thread.meter_pending.set(pending);
        0
    }
}

/// The meter this thread's allocations count toward; [`MeterId::NONE`] for
/// none.
pub(super) fn current() -> MeterId {
    THREAD.with(|thread| thread.meter.get())
}

/// Makes `id` this thread's meter and returns the one it replaces. What the
/// thread counted so far goes to its meter first, so a pool task's bytes
/// reach the owner's reading when the task ends rather than later.
pub(super) fn switch(id: MeterId) -> MeterId {
    THREAD.with(|thread| {
        let owed = thread.meter_pending.replace(0);
        let previous = thread.meter.replace(id);
        if !previous.is_none() && owed != 0 {
            credit(previous, owed);
        }
        previous
    })
}

/// One open meter. Dropping it frees its slot.
#[derive(Debug)]
pub struct Meter {
    id: MeterId,
}

impl Meter {
    /// A free meter starting from zero, or `None` when the global allocator
    /// does not report to meters or every slot is in use.
    pub fn take() -> Option<Meter> {
        let slot = (1..SLOTS).find(|&index| {
            TABLE[index]
                .taken
                .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
                .is_ok()
        })?;
        // A new generation, so guards and carries of the slot's earlier
        // meters no longer count here.
        let word = &TABLE[slot].word;
        let generation =
            generation_of(word.load(Ordering::Relaxed)).wrapping_add(1) & GENERATION_MASK;
        word.store(pack(generation, 0), Ordering::Relaxed);
        let meter = Meter {
            id: MeterId::new(slot, generation),
        };
        if !meter.reported() {
            return None;
        }
        // What the first meter's probe allocated is not the owner's work.
        word.store(pack(generation, 0), Ordering::Relaxed);
        Some(meter)
    }

    /// Whether the global allocator reports to meters, found once by
    /// allocating under this one.
    fn reported(&self) -> bool {
        const UNKNOWN: u8 = 0;
        const YES: u8 = 1;
        static REPORTED: AtomicU8 = AtomicU8::new(UNKNOWN);
        match REPORTED.load(Ordering::Relaxed) {
            UNKNOWN => {}
            known => return known == YES,
        }
        let entered = self.enter();
        let probe = std::hint::black_box(Box::new([0u8; 64]));
        let seen = self.bytes() > 0;
        drop(probe);
        drop(entered);
        REPORTED.store(if seen { YES } else { 2 }, Ordering::Relaxed);
        seen
    }

    /// Counts this thread's allocations toward the meter until the guard
    /// drops; pool tasks started meanwhile through a [`super::Carry`] count
    /// toward it too. A guard or carry that outlives the meter counts
    /// toward nothing.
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
            if thread.meter.get() == self.id {
                thread.meter_pending.get()
            } else {
                0
            }
        });
        // The slot keeps this meter's generation while the meter lives.
        let live = live_of(TABLE[self.id.slot()].word.load(Ordering::Relaxed));
        u64::try_from(live.saturating_add(pending as i64)).unwrap_or(0)
    }
}

impl Drop for Meter {
    fn drop(&mut self) {
        TABLE[self.id.slot()].taken.store(false, Ordering::Release);
    }
}

/// While alive, this thread's allocations count toward one meter; dropping
/// it restores the meter that was current before.
#[must_use = "the meter counts only while the guard lives"]
pub struct MeterGuard {
    previous: MeterId,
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
    use crate::alloc_trace::account_meter as account;
    use std::sync::Mutex;

    /// Meters take the lowest free slot, so tests that open meters run one
    /// at a time to know which slot each one gets.
    static SERIAL: Mutex<()> = Mutex::new(());

    fn slot(meter: &Meter) -> usize {
        meter.id.slot()
    }

    #[test]
    fn a_meter_counts_its_threads_and_carried_tasks_only() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
        assert_eq!(current(), MeterId::NONE);
    }

    /// A guard or carry outlives its meter, and a new meter takes the freed
    /// slot: what the stale guard and carry count must not reach the new
    /// meter, which belongs to a different operation.
    #[test]
    fn a_stale_guard_or_carry_does_not_count_toward_the_slots_next_meter() {
        let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let first = Meter::take().expect("a free slot");
        let first_slot = slot(&first);
        let stale_guard = first.enter();
        let stale_carry = crate::alloc_trace::carry();
        drop(first);

        let second = Meter::take().expect("a free slot");
        assert_eq!(slot(&second), first_slot, "the freed slot is reused");
        assert_eq!(second.bytes(), 0);

        // A pool task started from the stale carry.
        std::thread::spawn(move || {
            let _task = stale_carry.enter();
            account(8 << 20);
            account(1024);
        })
        .join()
        .unwrap();
        assert_eq!(
            second.bytes(),
            0,
            "stale carry counted toward the new meter"
        );

        // This thread still runs under the stale guard.
        account(4 << 20);
        assert_eq!(
            second.bytes(),
            0,
            "stale guard counted toward the new meter"
        );
        account(1024);
        drop(stale_guard);
        assert_eq!(
            second.bytes(),
            0,
            "stale guard's remainder reached the new meter"
        );

        // The new meter still counts its own work.
        {
            let _entered = second.enter();
            account(2 << 20);
        }
        let counted = second.bytes();
        assert!(((2 << 20)..3 << 20).contains(&counted), "{counted}");
        assert_eq!(current(), MeterId::NONE);
    }
}

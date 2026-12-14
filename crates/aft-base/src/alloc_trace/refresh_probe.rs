//! Allocator labels for the isolated refresh measurement process.

use super::{account, live_bytes, scope, Label, ScopeGuard};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::OnceLock;
use std::time::Instant;

#[derive(Clone, Copy)]
pub enum Owner {
    Memo,
    Answer,
    Declarers,
    SiteResults,
}

const OWNERS: [(Owner, &str); 4] = [
    (Owner::Memo, "refresh_memo_entries"),
    (Owner::Answer, "refresh_shared_answers"),
    (Owner::Declarers, "refresh_declarer_inputs"),
    (Owner::SiteResults, "refresh_site_results"),
];

static ENABLED: AtomicBool = AtomicBool::new(false);
static LABELS: OnceLock<[Label; OWNERS.len()]> = OnceLock::new();
static STARTED: OnceLock<Instant> = OnceLock::new();
static EVICTIONS: AtomicU64 = AtomicU64::new(0);
static RECOMPUTED: AtomicU64 = AtomicU64::new(0);

pub fn measuring() -> bool {
    STARTED.get().is_some()
}

pub fn note_memo(evictions: u64, recomputed: u64) {
    EVICTIONS.fetch_add(evictions, Relaxed);
    RECOMPUTED.fetch_add(recomputed, Relaxed);
}

pub fn memo_counts() -> (u64, u64) {
    (EVICTIONS.load(Relaxed), RECOMPUTED.load(Relaxed))
}

pub(crate) fn account_test_allocation(bytes: isize) {
    if ENABLED.load(Relaxed) {
        account(bytes);
    }
}

pub fn run<T>(op: impl FnOnce() -> T) -> T {
    STARTED
        .set(Instant::now())
        .expect("one refresh per probe process");
    if std::env::var_os("AFT_REFRESH_TRACE_OWNERS").is_none() {
        return op();
    }
    let labels = LABELS.get_or_init(|| OWNERS.map(|(_, name)| Label::custom(name)));
    // Keep counters active while individual worker scopes come and go.
    let mut scopes = labels.map(|label| Some(scope(label, None)));
    ENABLED.store(true, Relaxed);
    let result = op();
    ENABLED.store(false, Relaxed);
    for guard in scopes.iter_mut().rev() {
        drop(guard.take());
    }
    result
}

pub fn owner(owner: Owner) -> Option<ScopeGuard> {
    ENABLED
        .load(Relaxed)
        .then(|| scope(LABELS.get().unwrap()[owner as usize], None))
}

pub fn log_owners(phase: &str) {
    if ENABLED.load(Relaxed) {
        for &label in LABELS.get().unwrap() {
            eprintln!(
                "DISPATCH owner at {phase}: {} bytes={}",
                label.name(),
                live_bytes(label)
            );
        }
    }
}

#[cfg(target_os = "linux")]
pub fn log_memory_limit(growth: u64, ceiling: u64, files: usize, sites: usize) {
    if let Some(started) = STARTED.get() {
        let peak = crate::test_allocations::rss_high_water_bytes();
        eprintln!(
            "DISPATCH guard crossing: elapsed_ms={} growth={growth} ceiling={ceiling} files={files} sites={sites} peak_bytes={peak:?}",
            started.elapsed().as_millis(),
        );
        log_owners("guard crossing");
    }
}

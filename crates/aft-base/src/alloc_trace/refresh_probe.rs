//! Allocator labels for the isolated refresh measurement process.

use super::{account, live_bytes, scope, Label, ScopeGuard};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::OnceLock;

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

pub(crate) fn account_test_allocation(bytes: isize) {
    if ENABLED.load(Relaxed) {
        account(bytes);
    }
}

pub fn run<T>(op: impl FnOnce() -> T) -> T {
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

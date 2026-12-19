use super::AppContext;
#[cfg(feature = "test-support")]
use super::{App, DATABASE_SLOT_CONTENDED_FOR_TEST};
#[cfg(feature = "test-support")]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

pub fn persistence_call(ctx: &AppContext) -> Option<crate::protocol::Response> {
    ctx.database_runtime_refusal("retry", "db_set_host_state")
}

pub fn make_database_retry_due(ctx: &AppContext) {
    ctx.database_runtime_failure.lock().retry_at = Some(Instant::now() - Duration::from_secs(1));
}

#[cfg(feature = "test-support")]
pub fn database_state(ctx: &AppContext) -> u8 {
    ctx.database_runtime_state.load(Ordering::Acquire)
}

#[cfg(feature = "test-support")]
pub fn database_open_attempts(ctx: &AppContext) -> u64 {
    ctx.database_open_attempts.load(Ordering::Acquire)
}

#[cfg(feature = "test-support")]
pub fn database_failure(ctx: &AppContext) -> (Option<String>, Option<Instant>, Duration) {
    let failure = ctx.database_runtime_failure.lock();
    (failure.error.clone(), failure.retry_at, failure.backoff)
}

#[cfg(feature = "test-support")]
pub fn hold_database_slot(app: &App) -> impl Drop + '_ {
    app.db.lock()
}

#[cfg(feature = "test-support")]
pub fn on_database_slot_contention(callback: impl FnOnce() + 'static) {
    DATABASE_SLOT_CONTENDED_FOR_TEST.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(callback));
    });
}

use crate::context::{AppContext, ConfigureMaintenanceJob};

/// Queue a session's bash replay again behind the configure that superseded
/// it. A bind of an unchanged root may be answered while a bind that changes
/// the root waits, so its replay is normally still queued when that change
/// lands, and the changing bind replays only its own session. The replay
/// itself depends on the folder and the storage root alone; false when either
/// is no longer the bound one, or when the queue is full.
pub(super) fn requeue(ctx: &AppContext, job: &ConfigureMaintenanceJob) -> bool {
    let storage_root = crate::storage_path::storage_dir(ctx.config().storage_dir.as_deref());
    if ctx.canonical_cache_root_opt().as_ref() != Some(&job.canonical_cache_root)
        || storage_root != job.storage_root
    {
        return false;
    }
    let mut job = job.clone();
    job.generation = ctx.configure_generation();
    ctx.enqueue_configure_maintenance(job).is_ok()
}

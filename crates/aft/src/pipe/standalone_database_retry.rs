use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use aft::context::AppContext;
use aft::protocol::{RawRequest, Response};

use super::standalone_input::InputFrame;
use super::wake_standalone_loop_for_deferred_response;
use crate::dispatch::cancelled_deferred_response;

/// Keep the request and its input-budget reservation on the stdin loop. The
/// worker only opens the database; the original dispatch still owns the tool.
pub(crate) struct ParkedDatabaseRetry {
    pub(crate) frame: InputFrame,
    pub(crate) epoch: u64,
    pub(crate) id: String,
    command: String,
    finished: Arc<AtomicBool>,
}

impl ParkedDatabaseRetry {
    pub(crate) fn start(req: &RawRequest, frame: InputFrame, ctx: &Arc<AppContext>) -> Self {
        let epoch = ctx.database_open_epoch();
        let root = ctx.canonical_cache_root_opt();
        let config = ctx.config();
        let finished = Arc::new(AtomicBool::new(false));
        let worker_finished = Arc::clone(&finished);
        let worker_ctx = Arc::clone(ctx);
        let worker = std::thread::Builder::new()
            .name("aft-stdin-database-retry".into())
            .spawn(move || {
                let result = catch_unwind(AssertUnwindSafe(|| {
                    let _config = worker_ctx.pin_config_to(config);
                    worker_ctx.retry_database_runtime_for_epoch(epoch, root);
                }));
                if result.is_err() {
                    fail(&worker_ctx, epoch, "Database retry worker panicked".into());
                }
                worker_finished.store(true, Ordering::Release);
                wake_standalone_loop_for_deferred_response();
            });
        if let Err(error) = worker {
            fail(
                ctx,
                epoch,
                format!("Database retry worker could not start: {error}"),
            );
            finished.store(true, Ordering::Release);
        }
        Self {
            frame,
            epoch,
            id: req.id.clone(),
            command: req.command.clone(),
            finished,
        }
    }

    pub(crate) fn ready(&self, ctx: &AppContext) -> bool {
        self.finished.load(Ordering::Acquire) || self.epoch != ctx.database_open_epoch()
    }

    pub(crate) fn cancelled(self) -> Response {
        cancelled_deferred_response(&self.id, &self.command)
    }
}

fn fail(ctx: &AppContext, epoch: u64, message: String) {
    ctx.publish_database_open(epoch, |_| ctx.finish_database_runtime_error(message, true));
}

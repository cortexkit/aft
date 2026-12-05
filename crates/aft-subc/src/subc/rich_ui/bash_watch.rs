//! Defer carrier polling without holding an executor slot or using worker waits.

use super::super::*;
use crate::blocking_wait::ReplyBudget;
use crate::pending_response::DeferredResponseWake;
use crate::response_finalize::{DispatchOutcome, PendingResponse};

pub struct Watch {
    pub budget: ReplyBudget,
    wake: DeferredResponseWake,
    pending: std::sync::Mutex<Option<PendingResponse>>,
}

impl Watch {
    pub fn new(mut budget: ReplyBudget) -> Self {
        budget.deadline = budget
            .deadline
            .min(budget.received_at + Duration::from_secs(20));
        Self {
            budget,
            wake: DeferredResponseWake::default(),
            pending: std::sync::Mutex::new(None),
        }
    }

    pub(super) fn start(&self, request: &RawRequest, ctx: Arc<AppContext>) -> Response {
        debug_assert!(!request.worker_session());
        let _wake = self.wake.install();
        match crate::commands::bash_watch::handle_deferred_with_observation_only(
            request,
            ctx,
            self.budget,
            true,
        ) {
            DispatchOutcome::Immediate(response) => response,
            DispatchOutcome::Deferred(pending) => {
                *self.pending.lock().unwrap() = Some(pending);
                // This placeholder stays inside the executor. Only the completed
                // handler response is projected and sent to the carrier.
                Response::success(&request.id, json!({}))
            }
        }
    }

    pub(super) fn is_pending(&self) -> bool {
        self.pending.lock().unwrap().is_some()
    }

    pub(super) async fn finish(&self, ctx: &AppContext) -> Option<Response> {
        let mut pending = self.pending.lock().unwrap().take()?;
        loop {
            if let Some(response) = (pending.poll)(ctx) {
                return Some(response);
            }
            self.wake.notified().await;
        }
    }
}

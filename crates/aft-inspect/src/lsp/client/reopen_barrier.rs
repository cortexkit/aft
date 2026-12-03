use super::*;
use std::collections::BTreeMap;
use std::sync::Weak;

const REOPEN_BARRIER_TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Default)]
pub(super) struct ReopenBarriers {
    open_orders: Mutex<BTreeMap<u64, Weak<AtomicU64>>>,
}

impl ReopenBarriers {
    fn track(&self, open_order: u64, reply: &Arc<AtomicU64>) {
        let mut orders = self
            .open_orders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if reply.load(Ordering::Acquire) == 0 {
            orders.retain(|_, reply| reply.strong_count() > 0);
            orders.insert(open_order, Arc::downgrade(reply));
        }
    }

    pub(super) fn note_response(&self, sent_after: Option<u64>, received_order: u64) {
        let Some(sent_after) = sent_after else { return };
        let mut orders = self
            .open_orders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        orders.retain(|open_order, reply| {
            let Some(reply) = reply.upgrade() else {
                return false;
            };
            if *open_order <= sent_after {
                let _ =
                    reply.compare_exchange(0, received_order, Ordering::Release, Ordering::Relaxed);
                false
            } else {
                true
            }
        });
    }
}

pub(super) struct PendingReopenBarrier {
    sent_after: u64,
    deadline: Instant,
    reply: Weak<AtomicU64>,
}

impl PendingReopenBarrier {
    pub(super) fn is_live(&self, now: Instant) -> bool {
        self.deadline > now
            && self
                .reply
                .upgrade()
                .is_some_and(|reply| reply.load(Ordering::Acquire) == 0)
    }

    pub(super) fn unexpired_marker(&self) -> Option<u64> {
        self.is_live(Instant::now()).then_some(self.sent_after)
    }
}

impl LspClient {
    pub(in crate::lsp) fn track_reopen_barrier(&self, open_order: u64, reply: &Arc<AtomicU64>) {
        self.reopen_barriers.track(open_order, reply);
    }

    pub(super) fn reopen_request_marker(&self) -> Option<u64> {
        let orders = self
            .reopen_barriers
            .open_orders
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // The FIFO writer hasn't sent this request yet. Its eventual dispatch
        // must come after every didOpen at or below this order.
        (!orders.is_empty()).then(|| self.writer.observed_order())
    }

    pub(in crate::lsp) fn ensure_reopen_barrier(&self, open_order: u64, reply: &Arc<AtomicU64>) {
        self.ensure_reopen_barrier_until(
            open_order,
            reply,
            Instant::now() + REOPEN_BARRIER_TIMEOUT,
        );
    }

    fn ensure_reopen_barrier_until(
        &self,
        open_order: u64,
        reply: &Arc<AtomicU64>,
        deadline: Instant,
    ) {
        if self.watched_stale
            || self.ensure_can_send().is_err()
            || reply.load(Ordering::Acquire) != 0
        {
            return;
        }
        let Some(sent_after) = self
            .reopen_request_marker()
            .filter(|order| *order >= open_order)
        else {
            return;
        };
        let id = RequestId::Int(self.next_id.fetch_add(1, Ordering::Relaxed));
        let request = Request::new(id.clone(), "aft/syncBarrier", None);
        let Ok(payload) = serde_json::to_string(&request) else {
            return;
        };
        let Ok(mut pending) = self.lock_pending() else {
            return;
        };
        let now = Instant::now();
        pending.retain(|_, response| !matches!(response, PendingResponse::ReopenBarrier(barrier) if !barrier.is_live(now)));
        if pending.values().any(|response| {
            let marker = match response {
                PendingResponse::Request(_, marker) | PendingResponse::RustCheckBarrier(marker) => {
                    *marker
                }
                PendingResponse::ReopenBarrier(barrier) => Some(barrier.sent_after),
            };
            marker.is_some_and(|order| order >= open_order)
        }) || reply.load(Ordering::Acquire) != 0
        {
            return;
        }
        pending.insert(
            id.clone(),
            PendingResponse::ReopenBarrier(PendingReopenBarrier {
                sent_after,
                deadline,
                reply: Arc::downgrade(reply),
            }),
        );
        if self.writer.try_enqueue(payload).is_err() {
            // A busy writer is not evidence that the server stopped responding.
            pending.remove(&id);
        }
    }
}

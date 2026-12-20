//! Keeps a route's frames in order when some of them wait for their ledger
//! settlement.
//!
//! The ledger proxy holds a keyed call's terminal until its settlement
//! commits, while every other frame goes straight to the socket. Without this,
//! a route's `Goodbye` sent right after a keyed terminal reaches the socket
//! first, and the daemon then receives the terminal for a route it already
//! closed. A `Goodbye` therefore waits until the route's held terminals have
//! been forwarded, and every later frame for that route queues behind it. The
//! waiting happens in the settlement tasks, never in the proxy loop, so other
//! routes are not delayed.

use std::collections::{HashMap, VecDeque};
use std::sync::Arc;

use subc_protocol::FrameType;

use crate::memory::MemoryEstimate;
use crate::subc::memory_owners::CensusInstances;
use crate::subc::{RouteChannel, WriterFrame, WriterSender};

static INSTANCES: CensusInstances<RouteOrder> = CensusInstances::new();

pub(in crate::subc) fn retained_memory() -> MemoryEstimate {
    INSTANCES.measure(RouteOrder::memory)
}

#[derive(Default)]
pub(super) struct RouteOrder {
    routes: std::sync::Mutex<HashMap<RouteChannel, RouteQueue>>,
    next_slot: std::sync::atomic::AtomicU64,
}

#[derive(Default)]
struct RouteQueue {
    /// Held terminals taken while nothing was queued. Each is forwarded by
    /// its own task, and the queue waits until all of them have been.
    settling: usize,
    /// Frames that must leave in this order once `settling` is zero. A held
    /// terminal taken while frames are queued keeps its place as a `Pending`
    /// slot until its settlement finishes.
    queue: VecDeque<Slot>,
    /// One task is sending queued frames; others leave their frames to it.
    flushing: bool,
}

enum Slot {
    Pending(u64),
    Ready(Option<WriterFrame>),
}

/// A held terminal's place in its route's order.
pub(super) struct Ticket {
    route: RouteChannel,
    slot: Option<u64>,
}

impl RouteOrder {
    pub(super) fn tracked() -> Arc<Self> {
        let order = Arc::new(Self::default());
        INSTANCES.register(&order);
        order
    }

    fn memory(&self) -> MemoryEstimate {
        let Ok(routes) = self.routes.try_lock() else {
            return MemoryEstimate::busy();
        };
        let mut bytes = routes.capacity() * size_of::<(RouteChannel, RouteQueue)>();
        let mut frames = 0;
        let mut body_bytes = 0;
        let mut pending = 0;
        for route in routes.values() {
            bytes += route.queue.capacity() * size_of::<Slot>();
            pending += route.settling;
            for slot in &route.queue {
                match slot {
                    Slot::Pending(_) => pending += 1,
                    Slot::Ready(Some(frame)) => {
                        frames += 1;
                        body_bytes += frame.body().len();
                    }
                    Slot::Ready(None) => {}
                }
            }
        }
        MemoryEstimate::partial((bytes + body_bytes) as u64)
            .count("routes", routes.len())
            .count("queued_frames", frames)
            .count("queued_frame_bytes", body_bytes)
            .count("pending_terminals", pending)
            .gap("body_spare_capacity_shared_bodies_and_frames_outside_route_queue")
    }

    /// Takes a place for a terminal that is forwarded later by
    /// [`RouteOrder::complete`].
    pub(super) fn reserve(&self, route: RouteChannel) -> Ticket {
        let mut routes = self.routes.lock().unwrap();
        let queue = routes.entry(route).or_default();
        if queue.flushing || !queue.queue.is_empty() {
            let id = self
                .next_slot
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            queue.queue.push_back(Slot::Pending(id));
            return Ticket {
                route,
                slot: Some(id),
            };
        }
        queue.settling += 1;
        Ticket { route, slot: None }
    }

    /// Returns `frame` when it can be sent now. Otherwise it is queued and a
    /// settlement task sends it in order.
    pub(super) fn admit(&self, route: RouteChannel, frame: WriterFrame) -> Option<WriterFrame> {
        let mut routes = self.routes.lock().unwrap();
        let Some(queue) = routes.get_mut(&route) else {
            return Some(frame);
        };
        if queue.flushing
            || !queue.queue.is_empty()
            || (frame.header.ty == FrameType::Goodbye && queue.settling > 0)
        {
            queue.queue.push_back(Slot::Ready(Some(frame)));
            return None;
        }
        Some(frame)
    }

    /// Forwards a reserved terminal (`None` when it sends nothing), then any
    /// queued frames it was holding back. Returns false once the socket
    /// writer has closed.
    pub(super) async fn complete(
        &self,
        ticket: Ticket,
        frame: Option<WriterFrame>,
        actual: &WriterSender,
    ) -> bool {
        let mut open = true;
        match ticket.slot {
            None => {
                if let Some(frame) = frame {
                    open = actual.send(frame).await.is_ok();
                }
                let mut routes = self.routes.lock().unwrap();
                if let Some(queue) = routes.get_mut(&ticket.route) {
                    queue.settling -= 1;
                }
            }
            Some(id) => {
                let mut routes = self.routes.lock().unwrap();
                let slot = routes.get_mut(&ticket.route).and_then(|queue| {
                    queue
                        .queue
                        .iter_mut()
                        .find(|slot| matches!(slot, Slot::Pending(pending) if *pending == id))
                });
                if let Some(slot) = slot {
                    *slot = Slot::Ready(frame);
                }
            }
        }
        self.flush(ticket.route, actual).await && open
    }

    async fn flush(&self, route: RouteChannel, actual: &WriterSender) -> bool {
        let mut owner = false;
        let mut open = true;
        loop {
            let ready = {
                let mut routes = self.routes.lock().unwrap();
                let Some(queue) = routes.get_mut(&route) else {
                    return open;
                };
                if queue.flushing && !owner {
                    return open;
                }
                let mut ready = Vec::new();
                while queue.settling == 0 && matches!(queue.queue.front(), Some(Slot::Ready(_))) {
                    if let Some(Slot::Ready(Some(frame))) = queue.queue.pop_front() {
                        ready.push(frame);
                    }
                }
                if ready.is_empty() {
                    queue.flushing = false;
                    if queue.settling == 0 && queue.queue.is_empty() {
                        routes.remove(&route);
                    }
                    return open;
                }
                queue.flushing = true;
                owner = true;
                ready
            };
            for frame in ready {
                open &= actual.send(frame).await.is_ok();
            }
        }
    }
}

#[cfg(test)]
mod census_tests {
    use super::*;

    #[tokio::test]
    async fn owner_census_route_order_counts_frame_bytes_until_flush() {
        let order = RouteOrder::default();
        let route = crate::subc::route_key(42, 3);
        let ticket = order.reserve(route);
        let mut frame =
            crate::subc::build_goodbye_frame(subc_protocol::PROTOCOL_VERSION, 42, 3, 0).unwrap();
        frame.body = vec![0; 128];
        assert!(order.admit(route, frame.into()).is_none());
        let queued = order.memory();
        assert_eq!(queued.counts["queued_frames"], 1);
        assert_eq!(queued.counts["queued_frame_bytes"], 128);
        assert_eq!(queued.counts["routes"], 1);
        assert_eq!(queued.counts["pending_terminals"], 1);
        let (writer, mut reader) = tokio::sync::mpsc::channel(1);
        assert!(order.complete(ticket, None, &writer).await);
        assert_eq!(reader.try_recv().unwrap().body().len(), 128);
        let drained = order.memory();
        assert_eq!(drained.counts["queued_frames"], 0);
        assert_eq!(drained.counts["queued_frame_bytes"], 0);
        assert_eq!(drained.counts["routes"], 0);
        assert_eq!(drained.counts["pending_terminals"], 0);
        assert!(drained.estimated_bytes < queued.estimated_bytes);
    }
}

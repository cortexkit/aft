//! Finishes replies on blocking threads and sends them in order.
//!
//! Finishing a reply can save its full text to a file, write to SQLite, or take
//! a lock whose holder waits for the disk. The frame loop shares one thread with
//! every other task of the daemon connection, so that work must not run on it.
//!
//! Replies of one route, and replies of one session, are finished and sent in
//! the order the frame loop accepted them. All other replies are independent: a
//! reply that waits for the disk holds back only its own route and session.

use super::*;
use tokio::sync::{watch, Semaphore};

/// How many replies may be finished on blocking threads at once. A session has
/// at most one reply there at a time, so this many sessions must be stuck on the
/// disk before another session has to wait. The threads mostly sleep, and the
/// limit leaves most of the runtime's blocking threads to other work.
const MAX_BLOCKING_REPLIES: usize = 32;

pub(super) type Finish = Box<dyn FnOnce(&Executor) -> Result<PreparedReply, SubcError> + Send>;

/// A reply the frame loop has accepted but not finished.
pub(super) struct AcceptedReply {
    pub(super) route: RouteChannel,
    pub(super) root: ProjectRootId,
    pub(super) session: String,
    /// False when `finish` neither touches the filesystem nor takes a lock that
    /// a thread can hold while it waits for the disk.
    pub(super) may_block: bool,
    pub(super) finish: Finish,
}

/// What the tasks that finish and send replies need.
struct Shared {
    executor: Arc<Executor>,
    writer: WriterSender,
    metrics: Arc<DispatchPathMetrics>,
    shutdown: Arc<Notify>,
    blocking: Arc<Semaphore>,
}

/// The first reply that could not be finished, kept for the frame loop.
#[derive(Default)]
struct Failure {
    error: StdMutex<Option<SubcError>>,
    reported: Notify,
}

pub(in crate::subc) struct ReplyLane {
    replies: mpsc::UnboundedSender<AcceptedReply>,
    failure: Arc<Failure>,
}

impl ReplyLane {
    pub(super) fn spawn(
        executor: &Arc<Executor>,
        writer: &WriterSender,
        metrics: &Arc<DispatchPathMetrics>,
        shutdown: &Arc<Notify>,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (replies, receiver) = mpsc::unbounded_channel();
        let failure = Arc::new(Failure::default());
        let shared = Arc::new(Shared {
            executor: executor.clone(),
            writer: writer.clone(),
            metrics: metrics.clone(),
            shutdown: shutdown.clone(),
            blocking: Arc::new(Semaphore::new(MAX_BLOCKING_REPLIES)),
        });
        let task = tokio::spawn(run(receiver, shared, failure.clone()));
        (Self { replies, failure }, task)
    }

    pub(super) fn push(&self, reply: AcceptedReply) -> Result<(), SubcError> {
        self.replies
            .send(reply)
            .map_err(|_| SubcError::WriterClosed)
    }

    /// Resolves when a reply could not be finished or sent. The connection is
    /// then unusable and the frame loop ends with the returned error.
    pub(super) async fn failed(&self) -> SubcError {
        tokio::select! {
            biased;
            () = self.failure.reported.notified() => self
                .failure
                .error
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .take()
                .unwrap_or(SubcError::WriterClosed),
            () = self.replies.closed() => SubcError::WriterClosed,
        }
    }
}

impl Failure {
    fn report(&self, error: SubcError) {
        log::error!("subc attach: a deferred reply could not be finished: {error}");
        self.error
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert(error);
        self.reported.notify_one();
    }
}

async fn run(
    mut receiver: mpsc::UnboundedReceiver<AcceptedReply>,
    shared: Arc<Shared>,
    failure: Arc<Failure>,
) {
    let mut order = Order::default();
    let mut replies = tokio::task::JoinSet::new();
    let mut accepting = true;
    while accepting || !replies.is_empty() {
        tokio::select! {
            biased;
            Some(done) = replies.join_next() => match done {
                Ok(Ok(())) => {}
                // Dropping the receiver tells the frame loop.
                Ok(Err(SubcError::WriterClosed)) => break,
                Ok(Err(error)) => failure.report(error),
                Err(error) => failure.report(SubcError::WriterJoin(error)),
            },
            reply = receiver.recv(), if accepting => match reply {
                Some(reply) => {
                    let turn = order.next(&reply);
                    replies.spawn(finish_and_send(reply, turn, shared.clone()));
                }
                None => accepting = false,
            },
            // Teardown waits for this task. A reply that is still waiting for
            // the disk cannot be sent once the writer is gone, so don't let it
            // delay the exit.
            () = shared.writer.closed(), if !accepting => break,
        }
    }
}

async fn finish_and_send(
    reply: AcceptedReply,
    mut turn: Turn,
    shared: Arc<Shared>,
) -> Result<(), SubcError> {
    let _response_task = ResponseTaskGuard::new(&shared.metrics);
    #[cfg(test)]
    let _counted = tests::CountedReply::new(&shared.metrics);
    turn.wait_for_earlier(Stage::Finished).await;
    let permit = if reply.may_block {
        let permit = shared.blocking.clone().acquire_owned().await;
        Some(permit.expect("the blocking-reply limit is never closed"))
    } else {
        None
    };
    // Finishing acknowledges the completions a reply carries. Leave them
    // unacknowledged when the reply can no longer be sent.
    if shared.writer.is_closed() {
        return Err(SubcError::WriterClosed);
    }
    let finish = reply.finish;
    let prepared = match permit {
        Some(permit) => {
            let executor = shared.executor.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                finish(&executor)
            })
            .await
            .map_err(SubcError::WriterJoin)?
        }
        None => finish(&shared.executor),
    }?;
    // A later reply may be finished now, even while the writer is full, so
    // that the state it reports is read as early as possible.
    turn.reach(Stage::Finished);
    turn.wait_for_earlier(Stage::Sent).await;
    prepared
        .send(&shared.writer, &shared.metrics, &shared.shutdown)
        .await
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Stage {
    Accepted,
    Finished,
    Sent,
}

#[derive(PartialEq, Eq, Hash)]
enum OrderKey {
    Route(RouteChannel),
    Session(ProjectRootId, String),
}

/// The latest accepted reply of each route and session that is not sent yet.
#[derive(Default)]
struct Order {
    latest: HashMap<OrderKey, watch::Receiver<Stage>>,
}

impl Order {
    fn next(&mut self, reply: &AcceptedReply) -> Turn {
        // A sent, failed or aborted reply has dropped its sender.
        self.latest
            .retain(|_, earlier| earlier.has_changed().is_ok());
        let (stage, reached) = watch::channel(Stage::Accepted);
        let earlier = [
            OrderKey::Route(reply.route),
            OrderKey::Session(reply.root.clone(), reply.session.clone()),
        ]
        .into_iter()
        .filter_map(|key| self.latest.insert(key, reached.clone()))
        .collect();
        Turn { earlier, stage }
    }
}

/// A reply's place behind the earlier replies of its route and session.
/// Dropping it lets later replies pass, however this reply ended.
struct Turn {
    earlier: Vec<watch::Receiver<Stage>>,
    stage: watch::Sender<Stage>,
}

impl Turn {
    async fn wait_for_earlier(&mut self, stage: Stage) {
        for earlier in &mut self.earlier {
            // An error means that the earlier reply has ended.
            let _ = earlier.wait_for(|reached| *reached >= stage).await;
        }
    }

    fn reach(&self, stage: Stage) {
        self.stage.send_replace(stage);
    }
}

#[cfg(test)]
#[path = "lane_tests.rs"]
mod tests;

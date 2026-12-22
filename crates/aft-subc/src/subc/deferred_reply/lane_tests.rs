use super::*;
use std::sync::mpsc as std_mpsc;

const LIMIT: Duration = Duration::from_secs(30);

/// Counts a reply from its acceptance until it is sent or fails.
pub(super) struct CountedReply(Arc<DispatchPathMetrics>);

impl CountedReply {
    pub(super) fn new(metrics: &Arc<DispatchPathMetrics>) -> Self {
        metrics.lane_replies_live.fetch_add(1, Ordering::Relaxed);
        Self(metrics.clone())
    }
}

impl Drop for CountedReply {
    fn drop(&mut self) {
        self.0.lane_replies_live.fetch_sub(1, Ordering::Relaxed);
    }
}

struct Fixture {
    lane: ReplyLane,
    task: tokio::task::JoinHandle<()>,
    writer: WriterSender,
    written: mpsc::Receiver<WriterFrame>,
    root: ProjectRootId,
    _dir: tempfile::TempDir,
}

impl Fixture {
    fn new(writer_capacity: usize) -> Self {
        let (dir, root) = test_support::test_root("reply-lane");
        let (writer, written) = mpsc::channel(writer_capacity);
        let (lane, task) = ReplyLane::spawn(
            &Arc::new(Executor::new()),
            &writer,
            &Arc::new(DispatchPathMetrics::new()),
            &Arc::new(Notify::new()),
        );
        Self {
            lane,
            task,
            writer,
            written,
            root,
            _dir: dir,
        }
    }

    /// Accepts a reply on route `channel` whose finishing runs `work` first.
    fn push(
        &self,
        channel: u16,
        session: &str,
        corr: u64,
        may_block: bool,
        work: impl FnOnce() -> Result<(), SubcError> + Send + 'static,
    ) {
        let route = route_key(channel, 1);
        self.lane
            .push(AcceptedReply {
                route,
                root: self.root.clone(),
                session: session.into(),
                may_block,
                finish: Box::new(move |_| {
                    work()?;
                    Ok(PreparedReply {
                        frame: frame(route, corr),
                        trace: None,
                        claim: None,
                        fatal: None,
                        _held: None,
                    })
                }),
            })
            .unwrap();
    }

    async fn next(&mut self) -> u64 {
        tokio::time::timeout(LIMIT, self.written.recv())
            .await
            .expect("no reply was sent")
            .expect("writer channel closed")
            .header
            .corr
    }

    async fn failed(&self) -> SubcError {
        tokio::time::timeout(LIMIT, self.lane.failed())
            .await
            .expect("the failure was not reported")
    }
}

fn frame(route: RouteChannel, corr: u64) -> WriterFrame {
    Frame::build(
        FrameType::Response,
        control_flags(),
        route.channel,
        route.epoch,
        corr,
        Vec::new(),
    )
    .unwrap()
    .into()
}

/// Work that waits like a slow disk write until the returned sender sends or
/// is dropped. The receiver resolves when the work has started.
fn gate() -> (
    impl FnOnce() -> Result<(), SubcError> + Send + 'static,
    oneshot::Receiver<()>,
    std_mpsc::Sender<()>,
) {
    let (entered_tx, entered) = oneshot::channel();
    let (release, released) = std_mpsc::channel::<()>();
    let work = move || {
        let _ = entered_tx.send(());
        let _ = released.recv();
        Ok(())
    };
    (work, entered, release)
}

async fn reached(entered: oneshot::Receiver<()>) {
    tokio::time::timeout(LIMIT, entered)
        .await
        .expect("the reply never started finishing")
        .unwrap();
}

#[tokio::test]
async fn a_blocked_reply_does_not_hold_back_another_session() {
    let mut fixture = Fixture::new(8);
    let (work, entered, release) = gate();
    fixture.push(1, "slow", 1, true, work);
    reached(entered).await;
    fixture.push(2, "other", 2, true, || Ok(()));
    assert_eq!(fixture.next().await, 2);
    release.send(()).unwrap();
    assert_eq!(fixture.next().await, 1);
}

#[tokio::test]
async fn replies_of_one_route_or_session_are_finished_and_sent_in_order() {
    let mut fixture = Fixture::new(8);
    let finished = Arc::new(StdMutex::new(Vec::new()));
    let record = |corr| {
        let finished = finished.clone();
        move || {
            finished.lock().unwrap().push(corr);
            Ok(())
        }
    };
    let (work, entered, release) = gate();
    let first = record(1);
    fixture.push(1, "session", 1, true, move || {
        work()?;
        first()
    });
    reached(entered).await;
    fixture.push(2, "session", 2, true, record(2));
    fixture.push(1, "codemode-owner", 3, false, record(3));
    // Accepted after the two replies above and sent before them, so they had
    // their chance to overtake the blocked reply.
    fixture.push(3, "unrelated", 4, true, record(4));
    assert_eq!(fixture.next().await, 4);
    assert_eq!(*finished.lock().unwrap(), [4]);

    release.send(()).unwrap();
    assert_eq!(fixture.next().await, 1);
    let mut later = [fixture.next().await, fixture.next().await];
    later.sort();
    assert_eq!(later, [2, 3]);
    assert_eq!(finished.lock().unwrap()[..2], [4, 1]);
}

#[tokio::test]
async fn a_full_writer_does_not_delay_finishing_the_next_reply() {
    let mut fixture = Fixture::new(1);
    fixture
        .writer
        .try_send(frame(route_key(9, 1), 90))
        .ok()
        .expect("the writer has one free slot");
    fixture.push(1, "session", 1, true, || Ok(()));
    let (work, entered, release) = gate();
    fixture.push(1, "session", 2, true, work);
    reached(entered).await;
    release.send(()).unwrap();
    let mut sent = Vec::new();
    for _ in 0..3 {
        sent.push(fixture.next().await);
    }
    assert_eq!(sent, [90, 1, 2]);
}

#[tokio::test]
async fn blocking_replies_are_bounded_and_the_rest_wait_their_turn() {
    let mut fixture = Fixture::new(64);
    let mut releases = Vec::new();
    for index in 0..MAX_BLOCKING_REPLIES {
        let (work, entered, release) = gate();
        let channel = index as u16 + 1;
        fixture.push(channel, &format!("slow-{index}"), index as u64, true, work);
        reached(entered).await;
        releases.push(release);
    }
    let started = Arc::new(AtomicBool::new(false));
    let waiting = started.clone();
    fixture.push(500, "waits", 500, true, move || {
        waiting.store(true, Ordering::SeqCst);
        Ok(())
    });
    fixture.push(501, "needs-no-disk", 501, false, || Ok(()));
    assert_eq!(fixture.next().await, 501);
    assert!(
        !started.load(Ordering::SeqCst),
        "a reply passed the limit on blocking replies"
    );

    releases.remove(0).send(()).unwrap();
    let mut sent = [fixture.next().await, fixture.next().await];
    sent.sort();
    assert_eq!(sent, [0, 500]);
}

#[tokio::test]
async fn a_reply_that_cannot_be_finished_ends_the_loop_but_not_later_replies() {
    let mut fixture = Fixture::new(8);
    fixture.push(1, "session", 1, true, || {
        Err(SubcError::WriterBackpressureTimeout)
    });
    fixture.push(1, "session", 2, true, || Ok(()));
    assert_eq!(fixture.next().await, 2);
    assert!(matches!(
        fixture.failed().await,
        SubcError::WriterBackpressureTimeout
    ));
}

#[tokio::test]
async fn a_panic_while_finishing_is_an_error_and_not_a_closed_connection() {
    let fixture = Fixture::new(8);
    fixture.push(1, "session", 1, true, || panic!("fixture panic"));
    let error = fixture.failed().await;
    assert!(matches!(error, SubcError::WriterJoin(_)), "{error}");
    assert!(!error.is_connection_closed());
}

#[tokio::test]
async fn teardown_does_not_wait_for_a_reply_the_closed_writer_cannot_take() {
    let fixture = Fixture::new(8);
    let (work, entered, release) = gate();
    fixture.push(1, "session", 1, true, work);
    reached(entered).await;
    let finished = Arc::new(AtomicBool::new(false));
    let unsent = finished.clone();
    fixture.push(1, "session", 2, true, move || {
        unsent.store(true, Ordering::SeqCst);
        Ok(())
    });

    // The frame loop has ended and the writer is gone.
    drop(fixture.lane);
    drop(fixture.written);
    tokio::time::timeout(LIMIT, fixture.task)
        .await
        .expect("teardown waited for a blocked reply")
        .unwrap();
    drop(release);
    assert!(
        !finished.load(Ordering::SeqCst),
        "finishing acknowledges completions, so an unsendable reply must be left alone"
    );
}

#[tokio::test]
async fn a_shell_reply_is_built_off_the_loop_and_counted_until_it_is_sent() {
    let (_dir, root) = test_support::test_root("shell-reply-lane");
    let (writer, mut written) = mpsc::channel(8);
    let metrics = Arc::new(DispatchPathMetrics::new());
    let shutdown = Arc::new(Notify::new());
    let (delivery, _task) =
        Delivery::spawn(&Arc::new(Executor::new()), &writer, &metrics, &shutdown);
    let (work, entered, release) = gate();
    let route = route_key(7, 1);
    delivery
        .deliver_shell(
            ShellReply {
                identity: test_support::route_identity(&root, "session"),
                route,
                may_block: true,
                build: Box::new(move || {
                    work()?;
                    Ok(frame(route, 70))
                }),
                fatal: None,
            },
            &writer,
            &shutdown,
            &metrics,
        )
        .await
        .unwrap();
    reached(entered).await;
    assert_eq!(delivery.shell_replies_since().len(), 1);
    release.send(()).unwrap();
    let sent = tokio::time::timeout(LIMIT, written.recv())
        .await
        .expect("the shell reply was not sent")
        .unwrap();
    assert_eq!(sent.header.corr, 70);
    tokio::time::timeout(LIMIT, async {
        while !delivery.shell_replies_since().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a sent shell reply still counts as unanswered");
}

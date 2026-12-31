//! A deferred reply whose finishing waits for the disk, on the real frame loop.

use super::*;
use crate::tools_test_support::{
    deferred_inspect_root_count_for_test, install_deferred_inspect_body_gate_for_request_for_test,
};

const LIMIT: Duration = Duration::from_secs(30);
const PENDING_TASK: &str = "bash-0123456789abcdef";

fn dispatch_reads(request: RawRequest, ctx: &AppContext) -> Response {
    if request.command == "read" {
        Response::success(request.id, json!({"content": "other session"}))
    } else {
        dispatch(request, ctx)
    }
}

/// Leaves a finished task pending so reply finalization needs aft.db before
/// projecting the result for delivery.
fn leave_pending_completion(root: &Path, ctx: &AppContext, session: &str) {
    use crate::bash_background::persistence::{create_task_layout, write_task_at, PersistedTask};

    let storage = crate::bash_background::task_storage_dir(ctx);
    let task = create_task_layout(&storage, session, PENDING_TASK).unwrap();
    let mut metadata = PersistedTask::starting(
        PENDING_TASK.into(),
        session.into(),
        "echo queued-output".into(),
        root.into(),
        Some(root.into()),
        None,
        true,
        false,
    );
    metadata.harness = Some("runner".into());
    metadata.mark_terminal(crate::protocol::BgTaskStatus::Completed, Some(0), None);
    write_task_at(&task, &metadata).unwrap();
    std::fs::write(&task.paths.stdout, "queued-output\n").unwrap();
    std::fs::write(&task.paths.stderr, "").unwrap();
    std::fs::write(&task.paths.exit, "0\n").unwrap();
    ctx.bash_background()
        .replay_session(&storage, session)
        .unwrap();
    assert!(ctx
        .bash_background()
        .has_completions_for_session(Some(session)));
}

/// Holds aft.db like a thread whose write waits for the disk, until the
/// returned sender sends or is dropped.
async fn hold_database(ctx: &AppContext) -> std::sync::mpsc::Sender<()> {
    let db = ctx.db().expect("the bind opened aft.db");
    let (held_tx, held) = oneshot::channel();
    let (release, released) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _held = db.lock().unwrap();
        let _ = held_tx.send(());
        let _ = released.recv();
    });
    held.await.unwrap();
    release
}

async fn until(what: &str, mut reached: impl FnMut() -> bool) {
    tokio::time::timeout(LIMIT, async {
        while !reached() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("never happened: {what}"));
}

/// Stops the frame loop at the start of a turn while the test arranges what
/// that turn finds.
#[derive(Default)]
struct LoopPause {
    asked: AtomicBool,
    stopped: AtomicBool,
}

impl LoopPause {
    fn at_turn_start(&self) {
        while self.asked.load(Ordering::SeqCst) {
            self.stopped.store(true, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    async fn stop(self: &Arc<Self>) -> StoppedLoop {
        self.asked.store(true, Ordering::SeqCst);
        let stopped = StoppedLoop(self.clone());
        until("the frame loop stops", || {
            self.stopped.load(Ordering::SeqCst)
        })
        .await;
        stopped
    }
}

/// Lets the frame loop go on when it is dropped, also after a failed test.
struct StoppedLoop(Arc<LoopPause>);

impl Drop for StoppedLoop {
    fn drop(&mut self) {
        self.0.asked.store(false, Ordering::SeqCst);
    }
}

struct SlowReplies {
    daemon: Daemon,
    database: std::sync::mpsc::Sender<()>,
    _dir: tempfile::TempDir,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl SlowReplies {
    /// Answers the inspect requests `corrs` of route 1 and lets the frame loop
    /// find their results in one turn. Finishing their replies waits for the
    /// held database. Route 2 belongs to another session.
    async fn start(corrs: &[u64]) -> Self {
        let serial = crate::tools_test_support::deferred_inspect_test_lock();
        let (dir, root) = test_support::test_root("slow-deferred-reply");
        std::fs::write(root.as_path().join("README.md"), "# Fixture\n").unwrap();
        let ctx = test_support::test_ctx();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let pause = Arc::new(LoopPause::default());
        let turn = pause.clone();
        let hooks = stall_watchdog::FrameLoopTestHooks {
            before_turn_work: Some(Arc::new(move || turn.at_turn_start())),
            metrics: metrics.clone(),
            config: None,
            before_speech_open: None,
            before_frame: Arc::new(|| {}),
            writer_setup: None,
        };
        let mut daemon = Daemon::start_inner(
            root.as_path(),
            &ctx,
            json!({}),
            dispatch_reads,
            false,
            None,
            Some(hooks),
        )
        .await;
        daemon.metrics = metrics.clone();
        daemon
            .bind_session(root.as_path(), 1, true, "slow-disk")
            .await;
        daemon.bind_session(root.as_path(), 2, true, "other").await;
        ctx.wait_for_database_settled(Instant::now() + LIMIT).await;
        leave_pending_completion(root.as_path(), &ctx, "slow-disk");

        // The inspects of one project run one after another. Each gate is
        // taken when its inspect starts, so the next one can be installed then.
        let mut release_running: Option<std::sync::mpsc::SyncSender<()>> = None;
        let mut stopped = None;
        for (index, corr) in corrs.iter().enumerate() {
            let (started, release) =
                install_deferred_inspect_body_gate_for_request_for_test(&format!("subc-1-{corr}"));
            daemon
                .send(
                    FrameType::Request,
                    1,
                    *corr,
                    json!({"name":"inspect", "arguments":{"scope":"README.md", "sections":"diagnostics"}}),
                )
                .await;
            // The Pong comes after the turn that dispatched the call. The
            // call's own task ends when the call has been deferred.
            let ping = 900 + *corr;
            daemon.send(FrameType::Ping, 0, ping, Value::Null).await;
            assert_eq!(daemon.reply(0, ping).await.header.ty, FrameType::Pong);
            until("the call is deferred", || {
                metrics.response_tasks_live.load(Ordering::Relaxed) == 0
            })
            .await;
            if index + 1 == corrs.len() {
                stopped = Some(pause.stop().await);
            }
            if let Some(release) = release_running.replace(release) {
                release.send(()).unwrap();
            }
            started.recv_timeout(LIMIT).expect("inspect must defer");
        }
        release_running.unwrap().send(()).unwrap();
        until("every inspect is done", || {
            deferred_inspect_root_count_for_test(&ctx) == 0
        })
        .await;
        let database = hold_database(&ctx).await;
        // On a slow machine the maintenance that follows a bind comes due only
        // now, and its jobs wait for the database too. Always run that order.
        tokio::time::sleep(DRAIN_TICK_PERIOD).await;
        drop(stopped);
        Self {
            daemon,
            database,
            _dir: dir,
            _serial: serial,
        }
    }

    /// Waits until the frame loop has accepted `count` deferred replies.
    async fn accepted(&self, count: usize) {
        until("the frame loop accepts the deferred replies", || {
            self.daemon
                .metrics
                .lane_replies_live
                .load(Ordering::Relaxed)
                == count
        })
        .await;
    }

    /// Shows that the frame loop handled every frame sent before, without
    /// answering a request of the slow session.
    async fn loop_answers_ping(&mut self, corr: u64) {
        self.daemon
            .send(FrameType::Ping, 0, corr, Value::Null)
            .await;
        loop {
            let frame = self.daemon.recv().await;
            assert_ne!(
                (frame.header.channel, frame.header.corr),
                (1, 10),
                "the reply was sent while the database was held"
            );
            if frame.header.ty == FrameType::Pong && frame.header.corr == corr {
                break;
            }
        }
    }

    /// Lets the disk answer, ends the connection and returns the replies of
    /// route 1 in the order they were sent.
    async fn finish(mut self) -> Vec<Frame> {
        self.database.send(()).unwrap();
        let mut replies = vec![self.daemon.reply(1, 10).await];
        self.daemon
            .send(FrameType::Goodbye, 0, 0, Value::Null)
            .await;
        tokio::time::timeout(LIMIT, async {
            while let Some(frame) = read_frame(&mut self.daemon.socket).await.unwrap() {
                if frame.header.channel == 1 && matches!(frame.header.corr, 10 | 11) {
                    replies.push(frame);
                }
            }
        })
        .await
        .expect("the connection must close");
        self.daemon.join();
        replies
    }
}

fn assert_inspect_results(replies: &[Frame], corrs: &[u64]) {
    let sent: Vec<_> = replies.iter().map(|frame| frame.header.corr).collect();
    assert_eq!(sent, corrs, "one terminal per call, in order");
    for frame in replies {
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(frame.header.ty, FrameType::Response, "{body}");
        assert_eq!(body["isError"], false, "{body}");
        assert!(
            body["structuredContent"]["summary"]["diagnostics"].is_object(),
            "{body}"
        );
        assert!(
            body["structuredContent"].get("bg_completions").is_none(),
            "{body}"
        );
    }
}

#[tokio::test]
async fn slow_disk_reply_does_not_stop_another_sessions_calls() {
    let mut slow = SlowReplies::start(&[10]).await;
    // On Windows every call first reads which network folders it may touch, so
    // there it would wait for the database itself. The loop still must not.
    if cfg!(windows) {
        slow.accepted(1).await;
        slow.loop_answers_ping(1000).await;
        assert_inspect_results(&slow.finish().await, &[10]);
        return;
    }
    // The first turn of the frame loop meets the resolved reply. Use the
    // reader preset so the competing read doesn't need a head's saved edit mode.
    for corr in 20..23 {
        slow.daemon
            .send(
                FrameType::Request,
                2,
                corr,
                json!({"name":"read", "preset":"reader", "arguments":{"path":"README.md"}}),
            )
            .await;
        loop {
            let frame = slow.daemon.recv().await;
            let request = (frame.header.channel, frame.header.corr);
            assert_ne!(request, (1, 10), "the database was still held");
            if request == (2, corr) {
                assert_eq!(frame.header.ty, FrameType::Response);
                break;
            }
        }
    }
    slow.accepted(1).await;
    assert_inspect_results(&slow.finish().await, &[10]);
}

#[tokio::test]
async fn cancel_and_route_close_leave_a_reply_that_is_being_finished() {
    let mut slow = SlowReplies::start(&[10]).await;
    slow.accepted(1).await;
    slow.daemon
        .send(FrameType::Cancel, 1, 10, Value::Null)
        .await;
    slow.loop_answers_ping(1000).await;
    slow.daemon
        .send(FrameType::Goodbye, 1, 0, Value::Null)
        .await;
    slow.loop_answers_ping(1001).await;
    assert_inspect_results(&slow.finish().await, &[10]);
}

#[tokio::test]
async fn module_drain_leaves_a_reply_that_is_being_finished() {
    let mut slow = SlowReplies::start(&[10]).await;
    slow.accepted(1).await;
    let deadline = crate::bash_background::persistence::unix_millis() + 60_000;
    slow.daemon
        .send(
            FrameType::Push,
            0,
            0,
            json!({"op":"module.draining", "reason":"restart", "deadline_ms":deadline}),
        )
        .await;
    slow.loop_answers_ping(1000).await;
    assert_inspect_results(&slow.finish().await, &[10]);
}

#[tokio::test]
async fn deferred_replies_of_one_session_keep_their_order() {
    let mut slow = SlowReplies::start(&[10, 11]).await;
    slow.accepted(2).await;
    slow.loop_answers_ping(1000).await;
    assert_inspect_results(&slow.finish().await, &[10, 11]);
}

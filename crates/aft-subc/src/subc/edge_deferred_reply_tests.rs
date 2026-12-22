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

/// Leaves a finished background command unannounced, so the session's next
/// reply lists it. Building that list reads aft.db.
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
    metadata.harness = Some("opencode".into());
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

struct SlowReply {
    daemon: Daemon,
    database: std::sync::mpsc::Sender<()>,
    _dir: tempfile::TempDir,
    _serial: std::sync::MutexGuard<'static, ()>,
}

impl SlowReply {
    /// Request 10 on route 1 is answered, but finishing its reply waits for the
    /// held database. Route 2 belongs to another session.
    async fn start() -> Self {
        let serial = crate::tools_test_support::deferred_inspect_test_lock();
        let (dir, root) = test_support::test_root("slow-deferred-reply");
        std::fs::write(root.as_path().join("README.md"), "# Fixture\n").unwrap();
        let ctx = test_support::test_ctx();
        let mut daemon = Daemon::start(root.as_path(), &ctx, &[], dispatch_reads).await;
        daemon
            .bind_session(root.as_path(), 1, true, "slow-disk")
            .await;
        daemon.bind_session(root.as_path(), 2, true, "other").await;
        ctx.wait_for_database_settled(Instant::now() + LIMIT).await;
        leave_pending_completion(root.as_path(), &ctx, "slow-disk");

        let (started, release) =
            install_deferred_inspect_body_gate_for_request_for_test("subc-1-10");
        daemon.inspect(10).await;
        started.recv_timeout(LIMIT).expect("inspect must defer");
        let metrics = daemon.metrics.clone();
        until("the deferred call is set up", || {
            metrics.response_tasks_live.load(Ordering::Relaxed) == 0
        })
        .await;
        let database = hold_database(&ctx).await;
        release.send(()).unwrap();
        until("the inspect is done", || {
            deferred_inspect_root_count_for_test(&ctx) == 0
        })
        .await;
        Self {
            daemon,
            database,
            _dir: dir,
            _serial: serial,
        }
    }

    /// Waits until the frame loop has accepted `count` deferred replies.
    async fn accepted(&self, count: usize) {
        until("the frame loop accepts the deferred reply", || {
            self.daemon
                .metrics
                .response_tasks_live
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

    /// Lets the disk answer, ends the connection and returns every terminal
    /// frame of request 10.
    async fn finish(mut self) -> Vec<Frame> {
        self.database.send(()).unwrap();
        let mut terminals = vec![self.daemon.reply(1, 10).await];
        self.daemon
            .send(FrameType::Goodbye, 0, 0, Value::Null)
            .await;
        tokio::time::timeout(LIMIT, async {
            while let Some(frame) = read_frame(&mut self.daemon.socket).await.unwrap() {
                if (frame.header.channel, frame.header.corr) == (1, 10) {
                    terminals.push(frame);
                }
            }
        })
        .await
        .expect("the connection must close");
        self.daemon.join();
        terminals
    }
}

impl Daemon {
    async fn inspect(&mut self, corr: u64) {
        self.send(
            FrameType::Request,
            1,
            corr,
            json!({"name":"inspect", "arguments":{"scope":"README.md", "sections":"diagnostics"}}),
        )
        .await;
    }
}

fn assert_one_result_with_completion(terminals: &[Frame]) {
    assert_eq!(terminals.len(), 1, "exactly one terminal per call");
    let body: Value = serde_json::from_slice(&terminals[0].body).unwrap();
    assert_eq!(terminals[0].header.ty, FrameType::Response, "{body}");
    assert_eq!(body["isError"], false, "{body}");
    assert_eq!(
        body["structuredContent"]["bg_completions"][0]["task_id"], PENDING_TASK,
        "{body}"
    );
}

#[tokio::test]
async fn slow_disk_reply_does_not_stop_another_sessions_calls() {
    let mut slow = SlowReply::start().await;
    // Each answer takes at least one turn of the frame loop, so the loop meets
    // the resolved reply while these calls are served.
    for corr in 20..24 {
        slow.daemon
            .send(
                FrameType::Request,
                2,
                corr,
                json!({"name":"read", "arguments":{"path":"README.md"}}),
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
    assert_one_result_with_completion(&slow.finish().await);
}

#[tokio::test]
async fn cancel_and_route_close_leave_a_reply_that_is_being_finished() {
    let mut slow = SlowReply::start().await;
    slow.accepted(1).await;
    slow.daemon
        .send(FrameType::Cancel, 1, 10, Value::Null)
        .await;
    slow.loop_answers_ping(1000).await;
    slow.daemon
        .send(FrameType::Goodbye, 1, 0, Value::Null)
        .await;
    slow.loop_answers_ping(1001).await;
    assert_one_result_with_completion(&slow.finish().await);
}

#[tokio::test]
async fn module_drain_leaves_a_reply_that_is_being_finished() {
    let mut slow = SlowReply::start().await;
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
    assert_one_result_with_completion(&slow.finish().await);
}

#[tokio::test]
async fn deferred_replies_of_one_session_keep_their_order() {
    let mut slow = SlowReply::start().await;
    slow.accepted(1).await;
    let (started, release) = install_deferred_inspect_body_gate_for_request_for_test("subc-1-11");
    slow.daemon.inspect(11).await;
    started
        .recv_timeout(LIMIT)
        .expect("the second inspect must defer");
    slow.accepted(1).await;
    release.send(()).unwrap();
    slow.accepted(2).await;
    slow.loop_answers_ping(1000).await;
    slow.database.send(()).unwrap();
    let mut order = Vec::new();
    while order.len() < 2 {
        let frame = slow.daemon.recv().await;
        if frame.header.channel == 1 && matches!(frame.header.corr, 10 | 11) {
            assert_eq!(frame.header.ty, FrameType::Response);
            order.push(frame.header.corr);
        }
    }
    assert_eq!(order, [10, 11]);
    slow.daemon.finish().await;
}

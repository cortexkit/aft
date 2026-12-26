use super::*;
use aft_engine::test_bridge::bash_remote::ReplyBudgetTestExt as _;
use std::sync::atomic::{AtomicU64, Ordering};

const SESSION: &str = "quiet-watch";

struct QuietWatch {
    dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    task: String,
    pending: PendingResponse,
    token: crate::executor::JobCancellation,
    clock: Arc<AtomicU64>,
    pushes: std::sync::mpsc::Receiver<()>,
}

impl QuietWatch {
    fn start(reply_window: Duration) -> Self {
        Self::start_with_budget(|now| ReplyBudget::with_deadline(now, now + reply_window))
    }

    fn start_with_budget(budget: impl FnOnce(Instant) -> ReplyBudget) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(dir.path().into()),
                storage_dir: Some(dir.path().join("storage")),
                experimental_bash_background: true,
                ..Default::default()
            },
        ));
        let spawn: RawRequest = serde_json::from_value(json!({
            "id":"quiet-child", "command":"bash", "session_id":SESSION,
            "params":{"command":format!("{}; exit 7", crate::test_gate::gate("release", "sleep 0.02")), "background":true, "timeout":30_000}
        })).unwrap();
        let launched = crate::commands::bash::handle(&spawn, &ctx);
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap().to_owned();
        let token = crate::executor::JobCancellation::new();
        let clock = Arc::new(AtomicU64::new(0));
        let (tx, pushes) = std::sync::mpsc::channel();
        let origin = Instant::now();
        token.set_progress(crate::tool_progress::Progress::with_clock(
            {
                let clock = clock.clone();
                move || origin + Duration::from_millis(clock.load(Ordering::SeqCst))
            },
            move |_| tx.send(()).is_ok(),
        ));
        let request: RawRequest = serde_json::from_value(json!({
            "id":"quiet-watch", "command":"bash_watch", "session_id":SESSION,
            "worker_session":true, "params":{"task_id":task}
        }))
        .unwrap();
        let budget = budget(Instant::now());
        let outcome = {
            let _installed = crate::executor::install_job_cancellation(token.clone());
            handle_deferred_with_budget(&request, ctx.clone(), budget)
        };
        let DispatchOutcome::Deferred(pending) = outcome else {
            panic!("watch should wait")
        };
        Self {
            dir,
            ctx,
            task,
            pending,
            token,
            clock,
            pushes,
        }
    }

    fn tick(&self, at: u64) {
        self.clock.store(at, Ordering::SeqCst);
        self.pushes
            .recv_timeout(Duration::from_secs(30))
            .expect("silent running watch must report supervision");
    }

    fn result(&mut self) -> Response {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            if let Some(response) = (self.pending.poll)(&self.ctx) {
                return response;
            }
            assert!(Instant::now() < deadline, "watch failed to finish");
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for QuietWatch {
    fn drop(&mut self) {
        self.token.request_cancel();
        let _ = self.ctx.bash_background().kill(&self.task, SESSION);
    }
}

#[test]
fn bash_watch_keepalive_quiet_worker_finishes_with_real_result() {
    let mut h = QuietWatch::start(Duration::from_secs(20));
    for at in (30_000..=270_000).step_by(30_000) {
        h.tick(at);
    }
    assert!((h.pending.poll)(&h.ctx).is_none());
    std::fs::write(h.dir.path().join("release"), "").unwrap();
    let response = h.result();
    assert_eq!(response.data["exit_code"], 7, "{response:?}");
    assert_eq!(response.data["waited"]["reason"], "exited", "{response:?}");
}

#[test]
fn bash_watch_keepalive_stalled_state_read_goes_silent() {
    let mut h = QuietWatch::start(Duration::from_secs(20));
    h.tick(30_000);
    let task = h.ctx.bash_background().test_task(&h.task).unwrap();
    let held = task.test_state().lock().unwrap();
    assert!(h.pushes.recv_timeout(Duration::from_millis(250)).is_err());
    h.clock.store(150_000, Ordering::SeqCst);
    assert!(h.pushes.recv_timeout(Duration::from_millis(250)).is_err());
    drop(held);
    h.tick(150_000);
    std::fs::write(h.dir.path().join("release"), "").unwrap();
    assert_eq!(h.result().data["exit_code"], 7);
}

#[test]
fn bash_watch_keepalive_does_not_extend_reply_deadline() {
    static REPLY_MS: AtomicU64 = AtomicU64::new(0);
    let mut h = QuietWatch::start_with_budget(|now| {
        ReplyBudget::with_deadline(now, now + Duration::from_secs(2)).with_manual_clock(&REPLY_MS)
    });
    // Progress and reply time are independent. Wait for each keepalive before
    // advancing the reply clock, so all three are sent before the cutoff.
    for (reply_ms, progress_ms) in [(500, 30_000), (1000, 60_000), (1999, 90_000)] {
        REPLY_MS.store(reply_ms, Ordering::SeqCst);
        h.tick(progress_ms);
    }
    REPLY_MS.store(2000, Ordering::SeqCst);
    h.token.wake_waiters();
    let response = h.result();
    assert_eq!(response.data["status"], "running", "{response:?}");
    assert_eq!(response.data["waited"]["reason"], "timeout", "{response:?}");
    assert_eq!(response.data["waited"]["limit_ms"], 2000, "{response:?}");
    assert_eq!(response.data["waited"]["elapsed_ms"], 2000, "{response:?}");
}

#[test]
fn bash_watch_cancel_stops_waiting_but_leaves_silent_child_running() {
    let mut h = QuietWatch::start(Duration::from_secs(20));
    h.tick(30_000);
    h.token.request_cancel();
    let response = h.result();
    assert_eq!(response.data["code"], "watch_interrupted", "{response:?}");
    assert_eq!(
        h.ctx
            .bash_background()
            .observed_status(&h.task, SESSION, 0)
            .unwrap()
            .info
            .status,
        BgTaskStatus::Running
    );
    h.clock.store(150_000, Ordering::SeqCst);
    assert!(h.pushes.recv_timeout(Duration::from_millis(250)).is_err());
    std::fs::write(h.dir.path().join("release"), "").unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let snapshot = h
            .ctx
            .bash_background()
            .observed_status(&h.task, SESSION, 0)
            .unwrap();
        if snapshot.info.status.is_terminal() {
            assert_eq!(snapshot.exit_code, Some(7));
            break;
        }
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// AFT restarts while the watch waits: the command goes on, so the reply is
/// the one of a wait that ended, not an error.
#[test]
fn bash_watch_interrupted_by_a_restart_says_still_running() {
    let mut h = QuietWatch::start(Duration::from_secs(20));
    h.tick(30_000);
    h.token.request_cancel();
    let mut shutdown = h
        .pending
        .on_shutdown
        .take()
        .expect("a watch answers a restart");
    let task = h.ctx.bash_background().test_task(&h.task).unwrap();
    let response = {
        // The task saves its state, and the reply is due on the loop that
        // serves every other call.
        let _saving = task.test_state().lock().unwrap();
        let _no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
        shutdown(&h.ctx)
    };
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["status"], "running", "{response:?}");
    assert_eq!(response.data["waited"]["reason"], "timeout", "{response:?}");
    let text = response.data["output"].as_str().unwrap();
    assert!(text.contains("Still running after"), "{text}");
    assert!(
        text.contains("Call bash_watch again to keep waiting"),
        "{text}"
    );
    // The watch looked at the command without reading its output.
    assert!(!text.contains("No output yet"), "{text}");
}

/// What the watch saw while the command ran says nothing about its end, so the
/// call must be repeated to get the result.
#[test]
fn bash_watch_of_a_finished_command_is_repeated_after_a_restart() {
    let mut h = QuietWatch::start(Duration::from_secs(20));
    h.tick(30_000);
    std::fs::write(h.dir.path().join("release"), "").unwrap();
    assert_eq!(h.result().data["exit_code"], 7);
    let mut shutdown = h.pending.on_shutdown.take().unwrap();
    let response = shutdown(&h.ctx);
    assert_eq!(response.data["code"], "module_reloading", "{response:?}");
    assert_eq!(response.data["retryable"], true, "{response:?}");
}

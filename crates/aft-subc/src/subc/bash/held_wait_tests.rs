//! What ends a held call's sleep. The tests switch the safety round off, so a
//! change that announces itself to nobody leaves the call asleep.

use super::*;
use std::sync::Mutex;

const SESSION: &str = "held-call-wake";
/// Only a call that nothing woke up takes this long.
const HANG_GUARD: Duration = Duration::from_secs(60);

static WITHOUT_ROUNDS: Mutex<Vec<ProjectRootId>> = Mutex::new(Vec::new());

/// Whether a held call of `root` sleeps until something wakes it.
pub(super) fn without_rounds(root: &ProjectRootId) -> bool {
    WITHOUT_ROUNDS.lock().unwrap().contains(root)
}

struct Held {
    _dir: tempfile::TempDir,
    ctx: Arc<AppContext>,
    drain: drain::ModuleDrainWindow,
    replies: mpsc::Receiver<BashDeferredCompletion>,
    metrics: Arc<DispatchPathMetrics>,
    release: std::path::PathBuf,
}

impl Held {
    /// Start a call and return once it is asleep beside its running command.
    async fn start(mut arguments: Value) -> Self {
        let (dir, root) = crate::subc::test_support::test_root("held-call-wake");
        WITHOUT_ROUNDS.lock().unwrap().push(root.clone());
        let release = dir.path().join("release");
        arguments["command"] = json!(format!(
            "until [ -e '{}' ]; do sleep 0.02; done; echo released",
            release.display()
        ));
        let ctx = crate::subc::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.storage_dir = Some(dir.path().join("storage"));
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (tx, replies) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        let drain = drain::ModuleDrainWindow::default();
        let route = RouteChannel {
            channel: 11,
            epoch: 1,
        };
        submit_deferred_bash(
            false,
            &executor,
            &tx,
            &touch,
            &metrics,
            |req, ctx| crate::commands::bash::handle(&req, ctx),
            root,
            dir.path().into(),
            SESSION.into(),
            "held-call".into(),
            route,
            1,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            arguments,
            Default::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain.clone(),
            },
            BindTrust::FirstParty,
            crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            false,
            false,
            crate::subc::remote_policy::RemoteSource::None,
            Instant::now(),
        );
        let held = Self {
            _dir: dir,
            ctx,
            drain,
            replies,
            metrics,
            release,
        };
        tokio::time::timeout(HANG_GUARD, async {
            // The phase leaves `Spawning` when the call starts to wait. The
            // pause after it lets the first look at the task pass, so that
            // the change under test finds the call asleep.
            while !held
                .metrics
                .held_bash_calls
                .phase(route, 1)
                .is_some_and(|phase| !matches!(phase, drain::BashHoldPhase::Spawning))
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        })
        .await
        .expect("the call never started to wait");
        held
    }

    async fn reply(&mut self, cause: &str) -> Response {
        let reply = tokio::time::timeout(HANG_GUARD, self.replies.recv())
            .await
            .unwrap_or_else(|_| panic!("{cause} did not wake the held call"))
            .unwrap()
            .result
            .unwrap()
            .response;
        std::fs::write(&self.release, "").unwrap();
        assert!(reply.success, "{reply:?}");
        reply
    }
}

#[tokio::test]
async fn a_persons_message_wakes_the_held_call() {
    for pending in [false, true] {
        let mut held = Held::start(json!({"wait": true, "timeout": 120_000})).await;
        let request: RawRequest = serde_json::from_value(json!({
            "id": "message",
            "command": "bash_wait_detach",
            "session_id": SESSION,
            "pending": pending,
        }))
        .unwrap();
        let sent = crate::commands::bash_wait_detach::handle(&request, &held.ctx);
        assert_eq!(sent.data["detached"], true, "{sent:?}");
        let reply = held.reply("the message").await;
        assert!(
            reply.data.to_string().contains("a user message arrived"),
            "{reply:?}"
        );
    }
}

#[tokio::test]
async fn a_module_drain_wakes_the_held_call() {
    let mut held = Held::start(json!({"wait": true, "timeout": 120_000})).await;
    held.drain.begin(Instant::now() + HANG_GUARD);
    let reply = held.reply("the drain notice").await;
    assert_eq!(reply.data["status"], "running", "{reply:?}");
}

#[tokio::test]
async fn the_end_of_the_command_wakes_the_held_call() {
    let mut held = Held::start(json!({"wait": true, "timeout": 120_000})).await;
    std::fs::write(&held.release, "").unwrap();
    let reply = held.reply("the end of the command").await;
    assert_eq!(reply.data["status"], "completed", "{reply:?}");
    assert!(reply.data.to_string().contains("released"), "{reply:?}");
}

#[tokio::test]
async fn a_kill_from_elsewhere_wakes_the_held_call() {
    let mut held = Held::start(json!({"wait": true, "timeout": 120_000})).await;
    let registry = held.ctx.bash_background().clone();
    let killed = tokio::task::spawn_blocking(move || registry.abort_inflight(SESSION))
        .await
        .unwrap();
    assert_eq!(killed, Ok(1));
    let reply = tokio::time::timeout(HANG_GUARD, held.replies.recv())
        .await
        .expect("the kill did not wake the held call")
        .unwrap();
    assert_eq!(reply.result.unwrap().response.data["status"], "killed");
}

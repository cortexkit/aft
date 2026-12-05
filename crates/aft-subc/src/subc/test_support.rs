//! Fixtures shared by daemon-edge unit tests.

/// Write user configuration with indexes and views disabled for transport tests.
/// Default configure can start index builds that these tests do not exercise.
pub(super) fn bind_config_without_indexes(root: &std::path::Path) -> std::path::PathBuf {
    let path = root.join("protocol-user-config.json");
    std::fs::write(
        &path,
        r#"{"indexes":{"trigram":false,"semantic":false,"callgraph":false}}"#,
    )
    .unwrap();
    path
}
use super::*;
use crate::protocol::BgTaskStatus;
use crate::protocol::{
    BashCompletedFrame, BashLongRunningFrame, BashPatternMatchFrame, ConfigureWarningsFrame,
    ProgressFrame, StatusChangedFrame,
};
use serde_json::json;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

pub(super) struct GateWrite<W> {
    pub(super) inner: W,
    pub(super) armed: Arc<AtomicBool>,
    pub(super) entered: Option<oneshot::Sender<()>>,
    pub(super) release: oneshot::Receiver<()>,
    pub(super) passed: bool,
}

impl<W: AsyncWrite + Unpin> AsyncWrite for GateWrite<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        if self.armed.load(Ordering::Acquire) && !self.passed {
            if let Some(entered) = self.entered.take() {
                let _ = entered.send(());
            }
            match Pin::new(&mut self.release).poll(cx) {
                Poll::Pending => return Poll::Pending,
                Poll::Ready(_) => self.passed = true,
            }
        }
        Pin::new(&mut self.inner).poll_write(cx, bytes)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Frame metadata for a tracked request in tests that never write its frame.
pub(super) fn test_request_meta() -> RequestFrameMeta {
    RequestFrameMeta {
        ver: PROTOCOL_VERSION,
        flags: Flags::new(false, Priority::Interactive, false),
        deadline: None,
    }
}

pub(super) use super::consent_fixtures::test_root;

pub(super) fn test_git_family(
    name: &str,
) -> (
    tempfile::TempDir,
    ProjectRootId,
    tempfile::TempDir,
    ProjectRootId,
) {
    let (main_dir, main) = test_root(&format!("{name}-main"));
    let (linked_dir, linked) = test_root(&format!("{name}-linked"));
    let git = |args: &[&str]| {
        let result = std::process::Command::new("git")
            .current_dir(main.as_path())
            .args(args)
            .output()
            .unwrap();
        assert!(result.status.success(), "git {args:?}: {result:?}");
    };
    git(&["init"]);
    std::fs::write(
        main.as_path().join("lib.rs"),
        "pub fn needle() -> u32 { 1 }\n",
    )
    .unwrap();
    git(&["add", "lib.rs"]);
    git(&[
        "-c",
        "user.name=AFT",
        "-c",
        "user.email=aft@example.test",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-m",
        "fixture",
    ]);
    git(&[
        "worktree",
        "add",
        "--detach",
        linked.as_path().to_str().unwrap(),
        "HEAD",
    ]);
    (main_dir, main, linked_dir, linked)
}

pub(super) fn test_ctx() -> Arc<AppContext> {
    Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        crate::config::Config::default(),
    ))
}

pub(super) fn inspect_context(root: &Path) -> Arc<AppContext> {
    inspect_context_with_timeout(root, None)
}

pub(super) fn inspect_context_with_timeout(
    root: &Path,
    timeout_ms: Option<u64>,
) -> Arc<AppContext> {
    let mut config = crate::config::Config::default();
    config.project_root = Some(root.to_path_buf());
    if let Some(timeout_ms) = timeout_ms {
        config.inspect.diagnostics_timeout_ms = timeout_ms;
    }
    let ctx = Arc::new(crate::test_context(
        Box::new(crate::parser::TreeSitterProvider::new()),
        config,
    ));
    ctx.set_harness(crate::harness::Harness::Opencode);
    ctx
}

pub(super) fn wait_for_watcher_count(ctx: &AppContext, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let observed = ctx.watcher_registry_count();
        if observed == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "watcher count did not settle before deadline: expected={expected}, observed={observed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Sweep until `root` is forgotten, mirroring how production reaps.
///
/// `reap_idle_roots` probes actor idleness with a try-lock and retains the
/// root when the scheduler holds that lock — correct behavior, since the
/// real caller sweeps on a timer and simply catches the root next tick. A
/// test that asserts a single sweep succeeds is therefore asserting it wins
/// a lock race that nothing in production depends on: `register_actor` wakes
/// the scheduler, which grabs the same lock, and on a loaded runner that
/// window is wide enough to lose. Sweep to the outcome instead.
/// If task cleanup needs a second attempt, advance the sweep clock to its
/// retry deadline once instead of spending the test's time budget in backoff.
pub(super) fn reap_until_forgotten(
    root: &ProjectRootId,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    pending_binds: &HashMap<RouteChannel, PendingBind>,
    root_channels: &HashMap<ProjectRootId, HashSet<RouteChannel>>,
    executor: &Arc<Executor>,
    metrics: &DispatchPathMetrics,
) -> IdleReapOutcome {
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut sweep_clock_floor = None;
    loop {
        let now = Instant::now();
        let now = now.max(sweep_clock_floor.unwrap_or(now));
        let outcome = reap_idle_roots(
            now,
            live_roots,
            pending_binds,
            root_channels,
            executor,
            metrics,
        );
        if outcome.forgotten_deleted_roots.contains(root) {
            return outcome;
        }
        let meta = &live_roots[root];
        let retry_due = meta
            .reclaim_kill_submitted_at
            .map(|at| at + RECLAIM_KILL_RETRY);
        if sweep_clock_floor.is_none() && retry_due.is_some_and(|due| now < due) {
            let census = metrics.reap_census_for_test();
            if census["deleted_task_blockers"]["task_kill_backoff"] == 1 {
                sweep_clock_floor = retry_due;
                continue;
            }
        }
        if Instant::now() >= deadline {
            let actor_idle = executor.try_actor_is_idle(root);
            let ctx = executor.try_actor_context(root).flatten();
            let tasks_reclaimable = ctx.as_ref().and_then(|ctx| {
                ctx.bash_background()
                    .try_has_reclaimable_tasks_for_root(root)
            });
            #[cfg(unix)]
            let group_samples = ctx.as_ref().and_then(|ctx| {
                aft_engine::test_bridge::bash_remote::bash_background::registry::root_reclaim_tests::reclaim_group_samples(
                    ctx.bash_background(),
                    root,
                )
            });
            #[cfg(not(unix))]
            let group_samples = "not available on this platform";
            let kill_in_flight = meta
                .reclaim_kill_in_flight
                .as_ref()
                .map(|flag| flag.load(Ordering::Acquire));
            panic!(
                "deleted root was never forgotten: {root:?}; absence_count={}, presence_generation={}, actor_idle={actor_idle:?}, kill_in_flight={kill_in_flight:?}, kill_retry_due={retry_due:?}, sweep_at={now:?}, tasks_reclaimable={tasks_reclaimable:?}, group_samples={group_samples:?}, census={}",
                meta.consecutive_missing_sweeps,
                meta.presence_generation_seen,
                metrics.reap_census_for_test()
            );
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn wait_for_actor_root_count(app: &App, expected: usize) {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let observed = app.actor_root_count();
        if observed == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "actor root count did not settle before deadline: expected={expected}, observed={observed}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

pub(super) fn status_frame(seq: u64) -> PushFrame {
    status_frame_with_session(seq, None)
}

pub(super) fn status_frame_with_session(seq: u64, session_id: Option<&str>) -> PushFrame {
    PushFrame::StatusChanged(StatusChangedFrame {
        frame_type: "status_changed",
        session_id: session_id.map(str::to_string),
        snapshot: json!({ "seq": seq }),
    })
}

pub(super) fn completion_frame(task_id: &str) -> PushFrame {
    completion_frame_with_session(task_id, "session-1")
}

pub(super) fn completion_frame_with_session(task_id: &str, session_id: &str) -> PushFrame {
    PushFrame::BashCompleted(BashCompletedFrame {
        ingress_missed: None,
        launching_identity: None,
        changed_files: None,
        frame_type: "bash_completed",
        task_id: task_id.to_string(),
        session_id: session_id.to_string(),
        status: BgTaskStatus::Completed,
        exit_code: Some(0),
        command: format!("echo {task_id}"),
        output_preview: String::new(),
        bash_output_list_envelope: None,
        output_truncated: false,
        original_tokens: None,
        compressed_tokens: None,
        tokens_skipped: false,
        status_reason: None,
        remote_oom_kill: None,
        output_incomplete: false,
        live_descendants: Some(Vec::new()),
        live_descendants_omitted: 0,
        live_descendants_unavailable: None,
        live_descendants_summary: None,
    })
}

pub(super) fn long_running_frame(task_id: &str, elapsed_ms: u64) -> PushFrame {
    long_running_frame_with_session(task_id, "session-1", elapsed_ms)
}

pub(super) fn long_running_frame_with_session(
    task_id: &str,
    session_id: &str,
    elapsed_ms: u64,
) -> PushFrame {
    PushFrame::BashLongRunning(BashLongRunningFrame {
        launching_identity: None,
        frame_type: "bash_long_running",
        task_id: task_id.to_string(),
        session_id: session_id.to_string(),
        command: format!("sleep {elapsed_ms}"),
        elapsed_ms,
    })
}

pub(super) fn pattern_match_frame(session_id: &str) -> PushFrame {
    PushFrame::BashPatternMatch(BashPatternMatchFrame {
        durable_pending: false,
        launching_identity: None,
        batch: None,
        frame_type: "bash_pattern_match",
        task_id: "task-pattern".to_string(),
        session_id: session_id.to_string(),
        watch_id: "watch-1".to_string(),
        match_text: "needle".to_string(),
        match_offset: 7,
        context: "haystack needle".to_string(),
        once: true,
        reason: "pattern_match",
    })
}

pub(super) fn configure_warnings_frame(session_id: Option<&str>) -> PushFrame {
    PushFrame::ConfigureWarnings(ConfigureWarningsFrame {
        frame_type: "configure_warnings",
        session_id: session_id.map(str::to_string),
        project_root: "/tmp/subc-test".to_string(),
        warnings: Vec::new(),
    })
}

pub(super) fn route_identity(root: &ProjectRootId, session_id: &str) -> RouteIdentity {
    route_identity_with_trust(root, session_id, BindTrust::FirstParty)
}

pub(super) fn route_identity_with_trust(
    root: &ProjectRootId,
    session_id: &str,
    trust: BindTrust,
) -> RouteIdentity {
    route_identity_with_harness(root, session_id, trust, "opencode")
}

pub(super) fn route_identity_with_harness(
    root: &ProjectRootId,
    session_id: &str,
    trust: BindTrust,
    harness: &str,
) -> RouteIdentity {
    RouteIdentity::new(Arc::new(RouteIdentityData {
        output_scope: Default::default(),
        root: root.clone(),
        project_root: root.as_path().to_path_buf(),
        harness: harness.to_string(),
        session: session_id.to_string(),
        role: tool_provider::RouteRole::Legacy,
        trust,
        spawn_principal: AuthenticatedPrincipal::RouteBind {
            trust: bind_trust_sandbox_trust(trust),
            route_channel: 0,
            route_epoch: 0,
            project_root: root.as_path().to_path_buf(),
            harness: "opencode".to_string(),
            session_id: session_id.to_string(),
            principal_id: Some(match trust {
                BindTrust::FirstParty => "direct".to_string(),
                BindTrust::Untrusted => "unverified".to_string(),
            }),
        },
        consumer_elicitation_capable: false,
        held_reply: false,
        held_update: false,
        call_keepalive: false,
        call_yield: false,
        held_release: false,
        tool_result_body: false,
        disabled_tools: Arc::default(),
        run_scope: OnceLock::new(),
        call_mode: subc_protocol::call_mode::CallMode::Classic,
        scope: None,
        made_tool_call: AtomicBool::new(false),
        run_owner: None,
    }))
}

pub(super) fn progress_frame(request_id: &str, kind: ProgressKind, chunk: &str) -> PushFrame {
    PushFrame::Progress(ProgressFrame::new(request_id, kind, chunk))
}

pub(super) fn status_seq(frame: &PushFrame) -> Option<u64> {
    match frame {
        PushFrame::StatusChanged(status) => status.snapshot.get("seq").and_then(|v| v.as_u64()),
        _ => None,
    }
}

pub(super) fn completion_task(frame: &PushFrame) -> Option<&str> {
    match frame {
        PushFrame::BashCompleted(completion) => Some(completion.task_id.as_str()),
        _ => None,
    }
}

pub(super) fn push_frame_task_id(frame: &Frame) -> Option<String> {
    let body: serde_json::Value = serde_json::from_slice(&frame.body).expect("push body");
    body.get("task_id")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
}

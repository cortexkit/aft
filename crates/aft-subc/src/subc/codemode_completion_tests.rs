use super::*;
use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;

const PENDING_TASK: &str = "bash-0123456789abcdef";
const REPLY_TIMEOUT: Duration = Duration::from_secs(30);

struct CompletionFixture {
    routes: Fixture,
    ctx: Arc<AppContext>,
    executor: Arc<Executor>,
    read: Value,
}

impl CompletionFixture {
    fn new() -> Self {
        use crate::bash_background::persistence::{
            create_task_layout, write_task_at, PersistedTask,
        };
        use crate::protocol::BgTaskStatus;

        let routes = linked_fixture();
        let root = routes.head_root.as_path();
        let ctx = crate::subc::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(root.into());
            config.storage_dir = Some(root.join("test-storage"));
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.experimental_bash_background = true;
        });
        let executor = Arc::new(Executor::new());
        assert!(executor.register_actor(routes.head_root.clone(), ctx.clone()));
        let identity = routes.routes[&channel(1)].task_identity();
        let storage = crate::bash_background::task_storage_dir(&ctx);
        let task = create_task_layout(&storage, &identity.session, PENDING_TASK).unwrap();
        let mut metadata = PersistedTask::starting(
            PENDING_TASK.into(),
            identity.session.clone(),
            "echo queued-output".into(),
            root.into(),
            Some(root.into()),
            None,
            true,
            false,
        );
        // An older record has only a session, so it remains eligible for inline
        // delivery even when a deferred finalizer has no task identity installed.
        metadata.harness = Some(identity.harness);
        metadata.mark_terminal(BgTaskStatus::Completed, Some(0), None);
        write_task_at(&task, &metadata).unwrap();
        std::fs::write(&task.paths.stdout, "queued-output\n").unwrap();
        std::fs::write(&task.paths.stderr, "").unwrap();
        std::fs::write(&task.paths.exit, "0\n").unwrap();
        ctx.bash_background()
            .replay_session(&storage, &identity.session)
            .unwrap();
        assert!(ctx
            .bash_background()
            .has_completions_for_session(Some(&identity.session)));

        let path = root.join("notes.txt");
        std::fs::write(&path, "owner read contents\n").unwrap();
        Self {
            routes,
            ctx,
            executor,
            read: call("read", json!({"path":path})),
        }
    }

    async fn dispatch_nested(&self, body: Value, dispatch: DispatchFn) -> CallReplies {
        let run = channel(9);
        let effective = owner(admit(&self.routes.routes, run, Some(&body)));
        effective
            .run_scope
            .set(crate::subc::run_scope::RunScope::for_test(Some(
                Instant::now() + REPLY_TIMEOUT * 2,
            )))
            .ok()
            .expect("new run scope");
        let routes = overlay(&self.routes.routes, run, effective);
        dispatch_call(&routes, run, 1, &self.executor, &body, dispatch).await
    }

    async fn assert_top_level_delivery(&self) {
        let head = channel(1);
        let read = |corr| {
            dispatch_read(
                &self.routes.routes,
                head,
                corr,
                &self.executor,
                &self.read,
                audit_read,
            )
        };
        let first = read(2).await;
        assert!(first.contains("owner read contents"), "{first}");
        let first: Value = serde_json::from_str(&first).unwrap();
        let completions = first["structuredContent"]["bg_completions"]
            .as_array()
            .expect("owner's next reply carries the pending completion");
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0]["task_id"], PENDING_TASK);
        let identity = self.routes.routes[&head].task_identity();
        {
            let _identity = crate::bash_background::task_identity_scope(Some(identity.clone()));
            assert_eq!(
                self.ctx
                    .bash_background()
                    .ack_completions_for_session(Some(&identity.session), &[PENDING_TASK.into()]),
                [PENDING_TASK]
            );
        }
        let second = read(3).await;
        assert!(second.contains("owner read contents"), "{second}");
        let second: Value = serde_json::from_str(&second).unwrap();
        assert!(second["structuredContent"].get("bg_completions").is_none());
    }
}

fn dispatch_bash(mut request: RawRequest, ctx: &AppContext) -> Response {
    request.params["workdir"] = json!(ctx.config().project_root);
    crate::commands::bash::handle(&request, ctx)
}

struct ReleaseShell(PathBuf);

impl ReleaseShell {
    fn release(&self) {
        std::fs::write(&self.0, b"release").unwrap();
    }
}

impl Drop for ReleaseShell {
    fn drop(&mut self) {
        let _ = std::fs::write(&self.0, b"release");
    }
}

async fn bash_reply(replies: &mut CallReplies) -> bash::BashDeferredCompletion {
    tokio::time::timeout(REPLY_TIMEOUT, async {
        tokio::select! {
            Some(frame) = replies.plain.recv() => panic!("expected a shell result: {}", String::from_utf8_lossy(&frame.body)),
            reply = replies.bash.recv() => reply.expect("shell reply channel closed"),
        }
    })
    .await
    .expect("the shell reply arrives")
}

#[tokio::test]
async fn codemode_foreground_bash_leaves_pending_completion_for_owner() {
    let f = CompletionFixture::new();
    let release = ReleaseShell(f.routes.head_root.as_path().join("release"));
    let command = format!(
        "{}; printf 'foreground finished'",
        crate::test_gate::gate("'release'", "sleep 0.05")
    );
    let mut replies = f
        .dispatch_nested(
            call("bash", json!({"command":command, "timeout":60_000})),
            dispatch_bash,
        )
        .await;
    // Let the command exit only once the wait has started; an inline exit
    // during launch would never exercise terminal polling.
    tokio::time::timeout(REPLY_TIMEOUT, async {
        while replies.metrics.deferred_bash_waits_in_flight.load(Ordering::Relaxed) == 0 {
            tokio::select! {
                reply = bash_reply(&mut replies) => panic!("shell replied before polling: {:?}", reply.response_for_test()),
                _ = tokio::time::sleep(Duration::from_millis(5)) => {},
            }
        }
    }).await.expect("foreground shell reaches the deferred wait");
    release.release();
    let reply = bash_reply(&mut replies).await;
    let response = reply.response_for_test();
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["status"], "completed", "{response:?}");
    assert_eq!(response.data["exit_code"], 0);
    assert!(
        response.data.get("bg_completions").is_none(),
        "foreground poll carried the queued completion"
    );
    f.assert_top_level_delivery().await;
}

#[tokio::test]
async fn codemode_background_bash_handoff_leaves_pending_completion_for_owner() {
    let f = CompletionFixture::new();
    let release = ReleaseShell(f.routes.head_root.as_path().join("release"));
    let command = crate::test_gate::gate("'release'", "sleep 0.05");
    // A code-mode foreground wait never promotes on timeout. Its background
    // handoff is an explicit background launch that returns a live task id.
    let mut replies = f
        .dispatch_nested(
            call(
                "bash",
                json!({"command":command, "background":true, "timeout":60_000}),
            ),
            dispatch_bash,
        )
        .await;
    let reply = bash_reply(&mut replies).await;
    let response = reply.response_for_test();
    assert!(response.success, "{response:?}");
    assert_eq!(response.data["status"], "running", "{response:?}");
    let task = response.data["task_id"].as_str().expect("handoff task id");
    assert_ne!(task, PENDING_TASK);
    assert!(
        response.data.get("bg_completions").is_none(),
        "background handoff carried the queued completion"
    );
    f.assert_top_level_delivery().await;
    release.release();
    tokio::time::timeout(REPLY_TIMEOUT, async {
        while !f.ctx.bash_background().is_task_terminal(task) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("background command exits after release");
}

#[tokio::test]
async fn codemode_deferred_reply_leaves_pending_completion_for_owner() {
    let f = CompletionFixture::new();
    f.ctx.set_harness(crate::harness::Harness::Opencode);
    let mut replies = f
        .dispatch_nested(call("inspect", json!({})), |request, _| {
            panic!("expected deferred inspect, got plain {}", request.command)
        })
        .await;
    let pending = tokio::time::timeout(REPLY_TIMEOUT, async {
        tokio::select! {
            Some(frame) = replies.plain.recv() => panic!("expected a pending inspect: {}", String::from_utf8_lossy(&frame.body)),
            pending = replies.deferred.recv() => pending.expect("inspect must defer"),
        }
    }).await.expect("inspect registers a pending reply");
    let mut registry = PendingSubcResponses::default();
    registry.register(pending);
    let resolved = tokio::time::timeout(REPLY_TIMEOUT, async {
        loop {
            let mut ready = registry.poll_ready(&f.executor);
            if let Some(resolved) = ready.pop() {
                assert!(ready.is_empty());
                break resolved;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("inspect resolves the pending reply");
    let (writer, mut reader) = mpsc::channel(1);
    crate::subc::deferred_reply::deliver_resolved_subc_response(
        &writer,
        resolved,
        &f.routes.routes,
        &mut HashMap::new(),
        &f.executor,
        &ActiveToolCalls::default(),
        &Arc::new(Notify::new()),
        &replies.metrics,
        1024 * 1024,
    )
    .await
    .unwrap();
    let mut reply = reader.try_recv().expect("deferred reply reaches writer");
    reply.project_tool_result().unwrap();
    let body: Value = serde_json::from_slice(&reply.body).unwrap();
    assert_eq!(body["isError"], false, "{body}");
    let structured = body["structuredContent"]
        .as_object()
        .expect("code-mode receives structured results");
    assert!(
        !structured.contains_key("bg_completions"),
        "deferred reply carried the queued completion"
    );
    f.assert_top_level_delivery().await;
}

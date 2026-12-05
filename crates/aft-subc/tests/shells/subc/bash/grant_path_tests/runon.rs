    #[cfg(unix)]
    mod held_bash_contract {
        use super::*;
        use crate::bash_background::{registry::SCOPE_REVOKED_REASON, BgTaskStatus};
        use aft_engine::test_bridge::bash_remote::remote_wire::{Daemon, Script};

        #[test]
        fn held_bash_log_names_cancellation_without_promising_background_work() {
            use drain::BashLoopAnswer::{Cancel, Drain};
            for run_scoped in [false, true] {
                assert_eq!(
                    held_bash_handoff_action(true, run_scoped, Cancel),
                    "is being stopped because the call was cancelled"
                );
            }
            assert_eq!(
                held_bash_handoff_action(false, false, Cancel),
                "keeps running in the background"
            );
            assert_eq!(
                held_bash_handoff_action(true, false, Drain),
                "keeps running in the background"
            );
            assert_eq!(
                held_bash_handoff_action(true, true, Drain),
                "remains governed by its run scope"
            );
        }

        struct HeldCall {
            task_id: String,
            metrics: Arc<DispatchPathMetrics>,
            cancel: BashWaitCancel,
            replies: mpsc::Receiver<BashDeferredCompletion>,
        }

        async fn start(
            executor: &Arc<Executor>,
            root: &ProjectRootId,
            ctx: &AppContext,
            dispatch: DispatchFn,
            arguments: Value,
            worker: bool,
        ) -> HeldCall {
            let metrics = Arc::new(DispatchPathMetrics::new());
            let (events_tx, mut events) = mpsc::unbounded_channel();
            *metrics.lifecycle_probe.lock().unwrap() =
                Some(super::super::super::SubcTestLifecycleProbe::new(events_tx));
            let (_, mut cancel, _, head) = codemode_run_call(root);
            cancel.run_scope = None;
            cancel.scope = Some(head);
            let replies =
                with_bash_timing_for_test(Some(BashTimingForTest::new(Instant::now())), || {
                    deadline_test_call_controlled(
                        executor,
                        root,
                        dispatch,
                        arguments,
                        Instant::now(),
                        true,
                        worker,
                        metrics.clone(),
                        cancel.clone(),
                    )
                });
            tokio::time::timeout(Duration::from_secs(30), async {
                while let Some(event) = events.recv().await {
                    if matches!(
                        event,
                        super::super::super::SubcLifecycleEvent::BashCommandWaitReady { .. }
                    ) {
                        return;
                    }
                }
                panic!("held call must reach its foreground wait");
            })
            .await
            .unwrap();
            let task_id = ctx.bash_background().list(0)[0].info.task_id.clone();
            HeldCall {
                task_id,
                metrics,
                cancel,
                replies,
            }
        }

        fn job_cancels(daemon: &Daemon) -> usize {
                // Request-level Cancel only closes the runner's observation;
            // exec.cancel is the operation that stops the remote job.
            daemon
                .log()
                .lock()
                .unwrap()
                .iter()
                .filter(|(_, body)| body["method"] == "exec.cancel")
                .count()
        }

        async fn answer_from_loop(call: &HeldCall, root: &ProjectRootId, cancel: bool) {
            let route = RouteChannel {
                channel: 1,
                epoch: 1,
            };
            if cancel {
                assert!(call.metrics.held_bash_calls.request_cancel(route, 1));
            }
            let routes = HashMap::from([(
                route,
                super::super::super::test_support::route_identity(root, "deadline-session"),
            )]);
            let (tx, mut rx) = mpsc::channel(8);
            assert_eq!(
                answer_held_bash_calls_from_module_loop(&tx, &routes, &call.metrics, !cancel,)
                    .await
                    .unwrap(),
                1
            );
            let frame = rx.recv().await.unwrap().frame;
            if cancel {
                assert_eq!(frame.header.ty, FrameType::Error);
                let body: Value = serde_json::from_slice(&frame.body).unwrap();
                assert_eq!(body["code"], "cancelled");
                assert_eq!(body["detail"]["task_id"], call.task_id);
            }
        }

        async fn settled(ctx: &AppContext, task_id: &str) -> crate::bash_background::BgTaskInfo {
            wait_for_task_state(ctx, "held command terminal", |registry| {
                registry.is_task_terminal(task_id)
            })
            .await;
            owner_status(ctx, task_id)
        }

        #[tokio::test]
        async fn held_local_worker_cancel_stops_the_command() {
            let (dir, root, executor, ctx) = local_codemode_fixture();
            let release = dir.path().join("release");
            let _release = DeferredWaitReleaseGuard(vec![release.clone()]);
            let call = start(&executor, &root, &ctx, local_bash_stub,
                json!({"command":crate::test_gate::gate_exists(&format!("'{}'", release.display()), "sleep 0.02"), "timeout":60000}), true).await;
            answer_from_loop(&call, &root, true).await;
            assert_eq!(
                settled(&ctx, &call.task_id).await.status,
                BgTaskStatus::Killed
            );
        }

        #[tokio::test]
        async fn held_runon_worker_cancel_sends_one_job_cancel() {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::DetachSafeStages { position: 1 }).await;
            let call = start(
                &executor,
                &root,
                &ctx,
                remote_runon_stub,
                json!({"command":"uname -s", "runon":"linux", "timeout":60000}),
                true,
            )
            .await;
            daemon.wait_for_requests("exec.run", 1).await;
            wait_for_task_state(&ctx, "remote job accepted", |registry| {
                registry
                    .test_task(&call.task_id)
                    .unwrap()
                    .test_state()
                    .lock()
                    .unwrap()
                    .metadata()
                    .remote
                    .as_ref()
                    .unwrap()
                    .accepted
            })
            .await;
            answer_from_loop(&call, &root, true).await;
            assert_eq!(
                settled(&ctx, &call.task_id).await.status,
                BgTaskStatus::Killed
            );
            assert_eq!(
                job_cancels(&daemon),
                1,
                "one cancellation intent must send one exec.cancel"
            );
        }

        #[tokio::test]
        async fn held_worker_call_refuses_yield_with_scope() {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::DetachSafeStages { position: 1 }).await;
            let call = start(
                &executor,
                &root,
                &ctx,
                remote_runon_stub,
                json!({"command":"uname -s", "runon":"linux", "timeout":60000}),
                true,
            )
            .await;
            assert!(matches!(
                call.metrics.held_bash_calls.claim_for_yield(
                    RouteChannel {
                        channel: 1,
                        epoch: 1
                    },
                    1,
                    false,
                ),
                Err(super::super::super::call_yield::NotYieldable::Scope)
            ));
            assert_eq!(job_cancels(&daemon), 0);
            daemon.output_gate().notify_one();
            daemon.completion_gate().notify_one();
            assert_eq!(
                settled(&ctx, &call.task_id).await.status,
                BgTaskStatus::Completed
            );
        }

        #[tokio::test]
        async fn held_runon_carrier_changes_and_yield_detach_without_job_cancel() {
            for change in ["route-close", "rebind", "drain", "restart", "yield"] {
                let (daemon, _dir, root, executor, ctx) =
                    capture_fixture(Script::DetachSafeStages { position: 1 }).await;
                let mut call = start(
                    &executor,
                    &root,
                    &ctx,
                    remote_runon_stub,
                    json!({"command":"uname -s", "runon":"linux", "timeout":60000}),
                    change != "yield",
                )
                .await;
                daemon.wait_for_requests("exec.run", 1).await;
                match change {
                    // GOODBYE and rebind both cancel the old route's wait signal;
                    // connection loss cancels the connection's signal instead.
                    "route-close" | "rebind" => call.cancel.route.cancel(),
                    "restart" => call.cancel.connection.cancel(),
                    "drain" => answer_from_loop(&call, &root, false).await,
                    "yield" => {
                        let route = RouteChannel {
                            channel: 1,
                            epoch: 1,
                        };
                        let target = call
                            .metrics
                            .held_bash_calls
                            .claim_for_yield(route, 1, false)
                            .unwrap();
                        let identity = super::super::super::test_support::route_identity(
                            &root,
                            "deadline-session",
                        );
                        let (tx, mut rx) = mpsc::channel(8);
                        answer_yielded_bash_call(
                            &tx,
                            &identity,
                            &call.metrics,
                            route,
                            1,
                            target,
                            false,
                        )
                        .await
                        .unwrap();
                        let body: Value =
                            serde_json::from_slice(&rx.recv().await.unwrap().frame.body).unwrap();
                        assert_eq!(body["structuredContent"]["task_id"], call.task_id);
                    }
                    _ => unreachable!(),
                }
                let reply = tokio::time::timeout(Duration::from_secs(30), call.replies.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert!(
                    reply.result.is_none(),
                    "transport handoff does not complete the command"
                );
                assert!(
                    !owner_status(&ctx, &call.task_id).status.is_terminal(),
                    "{change}"
                );
                assert_eq!(job_cancels(&daemon), 0, "{change}");
                daemon.output_gate().notify_one();
                daemon.completion_gate().notify_one();
                assert_eq!(
                    settled(&ctx, &call.task_id).await.status,
                    BgTaskStatus::Completed,
                    "{change}"
                );
                assert_eq!(job_cancels(&daemon), 0, "{change}");
            }
        }

        #[tokio::test]
        async fn held_runon_confirmed_scope_end_sends_one_job_cancel() {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::DetachSafeStages { position: 1 }).await;
            let call = start(
                &executor,
                &root,
                &ctx,
                remote_runon_stub,
                json!({"command":"uname -s", "runon":"linux", "timeout":60000}),
                true,
            )
            .await;
            wait_for_task_state(&ctx, "remote job accepted", |registry| {
                registry
                    .test_task(&call.task_id)
                    .unwrap()
                    .test_state()
                    .lock()
                    .unwrap()
                    .metadata()
                    .remote
                    .as_ref()
                    .unwrap()
                    .accepted
            })
            .await;
            let scope = call.cancel.scope.unwrap();
            let registry = ctx.bash_background().clone();
            // scope.describe's confirmed-ended handler invokes this same kill.
            tokio::task::spawn_blocking(move || registry.kill_scope(&scope))
                .await
                .unwrap();
            let done = settled(&ctx, &call.task_id).await;
            assert_eq!(done.status, BgTaskStatus::Killed);
            assert_eq!(done.status_reason.as_deref(), Some(SCOPE_REVOKED_REASON));
            assert_eq!(job_cancels(&daemon), 1);
        }

        #[tokio::test]
        async fn held_runon_bash_kill_sends_one_job_cancel() {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::DetachSafeStages { position: 1 }).await;
            let call = start(
                &executor,
                &root,
                &ctx,
                remote_runon_stub,
                json!({"command":"uname -s", "runon":"linux", "timeout":60000}),
                true,
            )
            .await;
            wait_for_task_state(&ctx, "remote job accepted", |registry| {
                registry
                    .test_task(&call.task_id)
                    .unwrap()
                    .test_state()
                    .lock()
                    .unwrap()
                    .metadata()
                    .remote
                    .as_ref()
                    .unwrap()
                    .accepted
            })
            .await;
            let task_id = call.task_id.clone();
            let kill_ctx = ctx.clone();
            let result = tokio::task::spawn_blocking(move || {
                crate::commands::bash_kill::handle(
                    &RawRequest {
                        id: "explicit-kill".into(),
                        command: "bash_kill".into(),
                        lsp_hints: None,
                        session_id: Some("deadline-session".into()),
                        params: json!({"task_id":task_id}),
                    },
                    &kill_ctx,
                )
            })
            .await
            .unwrap();
            assert!(result.success, "{result:?}");
            assert_eq!(
                settled(&ctx, &call.task_id).await.status,
                BgTaskStatus::Killed
            );
            assert_eq!(job_cancels(&daemon), 1);
        }
    }

    #[cfg(unix)]
    async fn capture_fixture(
        script: aft_engine::test_bridge::bash_remote::remote_wire::Script,
    ) -> (
        aft_engine::test_bridge::bash_remote::remote_wire::Daemon,
        tempfile::TempDir,
        ProjectRootId,
        Arc<Executor>,
        Arc<AppContext>,
    ) {
        capture_fixture_with_claims(script, &["exec-remote/v1"]).await
    }

    /// [`capture_fixture`] with a runner that advertises `claims`.
    #[cfg(unix)]
    async fn capture_fixture_with_claims(
        script: aft_engine::test_bridge::bash_remote::remote_wire::Script,
        claims: &[&str],
    ) -> (
        aft_engine::test_bridge::bash_remote::remote_wire::Daemon,
        tempfile::TempDir,
        ProjectRootId,
        Arc<Executor>,
        Arc<AppContext>,
    ) {
        let daemon = aft_engine::test_bridge::bash_remote::remote_wire::daemon_with_capabilities(
            script, claims, 1,
        )
        .await;
        let (dir, root) = super::super::test_support::test_root("runon-capture");
        assert!(std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .status()
            .unwrap()
            .success());
        REMOTE_RUNON_CONNECTION
            .lock()
            .unwrap()
            .insert(dir.path().into(), daemon.connection().clone());
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.remote_exec.enabled = true;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.foreground_wait_window_ms = 15_000;
            config.experimental_bash_background = true;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        (daemon, dir, root, executor, ctx)
    }

    #[cfg(unix)]
    fn capture_call(
        executor: &Arc<Executor>,
        root: &ProjectRootId,
        arguments: Value,
    ) -> mpsc::Receiver<BashDeferredCompletion> {
        // These tests control the runner's first record, not how long AFT takes
        // to register the command. Freeze that startup deadline so a busy host
        // cannot refuse the fixture.
        with_bash_timing_for_test(Some(BashTimingForTest::new(Instant::now())), || {
            deadline_test_call(executor, root, remote_runon_stub, arguments)
        })
    }

    /// The remote bash handler, held after it has registered the task and
    /// before it returns, until the test releases `BashTimingForTest::result`.
    /// The launch reply is decided only after this dispatch returns, so a test
    /// can let the runner accept or finish the job first and fix that ordering.
    #[cfg(unix)]
    fn held_remote_runon_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
        let response = remote_runon_stub(req, ctx);
        *timing.task_id.lock().unwrap() = response.data["task_id"].as_str().map(str::to_owned);
        timing.committed.notify_one();
        let (released, _) = timing
            .result
            .1
            .wait_timeout_while(
                timing.result.0.lock().unwrap(),
                Duration::from_secs(60),
                |released| !*released,
            )
            .unwrap();
        assert!(*released, "the held remote dispatch was never released");
        response
    }

    /// Starts a call through [`held_remote_runon_stub`] with the given timing
    /// and wait signals. Returns once the task is registered, with its id; the
    /// dispatch stays held until the test releases `timing.result`.
    #[cfg(unix)]
    async fn held_capture_call(
        executor: &Arc<Executor>,
        root: &ProjectRootId,
        arguments: Value,
        timing: Arc<BashTimingForTest>,
        cancel: BashWaitCancel,
    ) -> (mpsc::Receiver<BashDeferredCompletion>, String) {
        held_capture_call_with_metrics(
            executor,
            root,
            arguments,
            timing,
            cancel,
            Arc::new(DispatchPathMetrics::new()),
            Instant::now(),
        )
        .await
    }

    /// [`held_capture_call`] with the caller's dispatch metrics, which hold the
    /// call's entry in the held-bash-call table the module loop answers from.
    #[cfg(unix)]
    async fn held_capture_call_with_metrics(
        executor: &Arc<Executor>,
        root: &ProjectRootId,
        arguments: Value,
        timing: Arc<BashTimingForTest>,
        cancel: BashWaitCancel,
        metrics: Arc<DispatchPathMetrics>,
        received_at: Instant,
    ) -> (mpsc::Receiver<BashDeferredCompletion>, String) {
        let rx = with_bash_timing_for_test(Some(timing.clone()), || {
            deadline_test_call_controlled(
                executor,
                root,
                held_remote_runon_stub,
                arguments,
                received_at,
                false,
                false,
                metrics,
                cancel,
            )
        });
        tokio::time::timeout(Duration::from_secs(60), timing.committed.notified())
            .await
            .expect("the remote task must be registered");
        let task_id = timing.task_id.lock().unwrap().clone();
        (
            rx,
            task_id.expect("the remote handler must return a task id"),
        )
    }

    /// Polls the task registry until `ready` holds; `what` names the state
    /// in the failure message. The timeout is only a hang watchdog.
    #[cfg(unix)]
    async fn wait_for_task_state(
        ctx: &AppContext,
        what: &str,
        ready: impl Fn(&crate::bash_background::BgTaskRegistry) -> bool,
    ) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while !ready(ctx.bash_background()) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("the remote task never reached: {what}"));
    }

    #[cfg(unix)]
    fn capture_cancel() -> BashWaitCancel {
        BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: None,
            scope: None,
            late_results: false,
            ledger_carrier: None,
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn runon_progress_replaces_admission_text_in_launch_and_promotion_replies() {
        let note =
            "The remote job is waiting for a free build host (2m 10s so far): plain <detail>.";
        for background in [false, true] {
            let response = Response::success(
                "progress",
                json!({
                    "task_id": "bash-progress", "status": "starting",
                    "remote_admission_note": note,
                }),
            );
            let reply = foreground_runon_reply(
                response,
                Some(Instant::now()),
                background,
                &capture_cancel(),
                None,
                1_000,
                false,
                true,
            );
            let output = reply.data["output"].as_str().unwrap();
            assert!(output.contains(note), "{output}");
            assert!(!output.contains(REMOTE_ADMISSION_PENDING_NOTE), "{output}");
            assert!(output.contains("completion reminder"), "{output}");
            assert_eq!(output.matches(REMOTE_INPUT_CAPTURE_WARNING).count(), 1);
            let accepted = accepted_runon_launch_reply(None, &reply);
            let output = accepted.data["output"].as_str().unwrap();
            assert!(!output.contains(note), "{output}");
            assert!(!output.contains(REMOTE_INPUT_CAPTURE_WARNING), "{output}");
            assert!(accepted.data.get("remote_admission_note").is_none());
        }
    }

    #[cfg(unix)]
    #[derive(Clone, Copy)]
    enum ReplyDecided {
        AfterAcceptance,
        BeforeAcceptance,
    }

    #[cfg(unix)]
    fn assert_launch_reply(
        done: &BashDeferredCompletion,
        task_id: &str,
        case: &str,
        decided: ReplyDecided,
    ) {
        let response = done.response_for_test();
        let text = done.text_for_test().unwrap();
        assert!(response.success, "{case}: {response:?}");
        assert_eq!(response.data["task_id"], task_id, "{case}: {response:?}");
        match decided {
            ReplyDecided::AfterAcceptance => {
                assert_eq!(response.data["status"], "running", "{case}: {response:?}");
                assert_ne!(
                    response.data["remote_phase"], "submitting",
                    "{case}: accepted launch must not appear pending: {response:?}"
                );
                assert!(
                    response.data["remote_job_id"].as_str().is_some(),
                    "{case}: accepted launch must carry the runner job ID: {response:?}"
                );
                assert!(
                    !text.contains(REMOTE_ADMISSION_PENDING_NOTE),
                    "{case}: accepted launch must not carry the no-rerun note: {text}"
                );
                assert!(
                    !text.contains(REMOTE_INPUT_CAPTURE_WARNING),
                    "{case}: {text}"
                );
                assert!(
                    !response.data.to_string().contains("hasn't confirmed"),
                    "{case}: {response:?}"
                );
            }
            ReplyDecided::BeforeAcceptance => {
                assert_eq!(response.data["status"], "starting", "{case}: {response:?}");
                assert_eq!(
                    response.data["remote_phase"], "submitting",
                    "{case}: {response:?}"
                );
                assert!(
                    response.data["remote_job_id"].is_null(),
                    "{case}: {response:?}"
                );
                assert!(
                    text.contains(REMOTE_ADMISSION_PENDING_NOTE),
                    "{case}: {text}"
                );
                assert!(
                    text.contains(REMOTE_INPUT_CAPTURE_WARNING),
                    "{case}: {text}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_draining_retry_waits_for_accepted() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) =
            capture_fixture(Script::DrainingGatedAcceptance).await;
        let timing = BashTimingForTest::new(Instant::now());
        let (mut rx, registered_task) = held_capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":600_000}),
            timing.clone(),
            capture_cancel(),
        )
        .await;
        daemon.wait_for_requests("exec.run", 2).await;
        assert_eq!(
            ctx.bash_background()
                .runon_inputs_captured(&registered_task, "deadline-session"),
            Some(false)
        );
        BashTimingForTest::release(&timing.result);
        let launch = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .expect("the gated retry must not hold the launch reply")
            .unwrap();
        let response = launch.response_for_test();
        let task_id = response.data["task_id"].as_str().unwrap().to_owned();
        assert_eq!(response.data["status"], "starting", "{response:?}");
        assert!(launch
            .text_for_test()
            .unwrap()
            .contains(REMOTE_INPUT_CAPTURE_WARNING));
        assert_eq!(task_id, registered_task);
        assert!(rx.try_recv().is_err(), "the call has one launch reply");
        daemon.acceptance_gate().notify_one();
        wait_for_task_state(&ctx, "retry accepted", |registry| {
            registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
        })
        .await;
        assert!(
            rx.try_recv().is_err(),
            "acceptance does not send a second launch reply"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn background_runon_draining_retry_can_be_killed_after_launch_reply() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) = capture_fixture(Script::Draining {
            refusals: u32::MAX,
            retry_after_ms: Some(10000),
        })
        .await;
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":10000}),
        );
        daemon.wait_for_requests("exec.run", 1).await;
        let launch = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("the background task id must be returned before the draining retry")
            .unwrap();
        let task_id = launch.response_for_test().data["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(launch.response_for_test().data["status"], "starting");
        assert!(launch
            .text_for_test()
            .unwrap()
            .contains(REMOTE_INPUT_CAPTURE_WARNING));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let task = ctx.bash_background().test_task(&task_id).unwrap();
                if task
                    .test_state()
                    .lock()
                    .unwrap()
                    .metadata()
                    .remote
                    .as_ref()
                    .unwrap()
                    .terminal
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("draining refusal must arrive before cancellation");
        assert_eq!(
            ctx.bash_background()
                .runon_inputs_captured(&task_id, "deadline-session"),
            Some(false)
        );
        let snapshot = ctx
            .bash_background()
            .observed_status(&task_id, "deadline-session", 0)
            .unwrap();
        assert_eq!(
            snapshot.info.status,
            crate::protocol::BgTaskStatus::Starting
        );
        assert!(snapshot
            .remote_phase_note
            .unwrap()
            .contains("capturing inputs"));
        let registry = ctx.bash_background().clone();
        let killed_task = task_id.clone();
        tokio::task::spawn_blocking(move || registry.kill(&killed_task, "deadline-session"))
            .await
            .unwrap()
            .unwrap();
        wait_for_task_state(&ctx, "killed", |registry| {
            registry.is_task_terminal(&task_id)
        })
        .await;
        wait_for_task_state(&ctx, "kill completion queued", |registry| {
            registry.has_completions_for_session(Some("deadline-session"))
        })
        .await;
        let completion = ctx
            .bash_background()
            .drain_completions_for_session(Some("deadline-session"))
            .into_iter()
            .find(|completion| completion.task_id == task_id)
            .expect("the killed task's completion must be retained");
        assert_eq!(completion.status, crate::protocol::BgTaskStatus::Killed);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_blocking_wait_keeps_its_own_limit() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for mode in ["wait", "block_to_completion"] {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::GatedAcceptance).await;
            // Bound the caller's wait, not the remote command's lifetime: a busy
            // host must not end the registered task before the runner receives it.
            ctx.update_config(|config| config.bash.worker_wait_max_ms = 700);
            let mut timing = BashTimingForTest::new(Instant::now());
            Arc::get_mut(&mut timing).unwrap().capture_wait = Some(Duration::from_millis(150));
            let started = Instant::now();
            let mut args = json!({"command":"uname -s", "runon":"linux", "timeout":600_000});
            args[mode] = json!(true);
            let (mut rx, task_id) =
                held_capture_call(&executor, &root, args, timing.clone(), capture_cancel()).await;
            daemon.wait_for_requests("exec.run", 1).await;
            BashTimingForTest::release(&timing.result);
            let done = tokio::time::timeout(Duration::from_secs(60), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                started.elapsed() >= Duration::from_millis(700),
                "{mode} ended at the capture deadline instead of its own limit"
            );
            assert!(done
                .text_for_test()
                .unwrap()
                .contains(REMOTE_INPUT_CAPTURE_WARNING));
            assert_eq!(done.response_for_test().data["task_id"], task_id);
            assert_eq!(done.response_for_test().data["remote_phase"], "submitting");
            assert!(!ctx.bash_background().is_task_terminal(&task_id));
            daemon.acceptance_gate().notify_one();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_pre_acceptance_refusal_ends_subc_worker_wait_promptly() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for (reason, detail) in [
            ("runner_full", Some("hosted_host_full")),
            ("network_unsupported", None),
            ("queue_wait_exceeded", None),
        ] {
            for mode in ["wait", "block_to_completion"] {
                let (daemon, _dir, root, executor, ctx) =
                    capture_fixture(Script::GatedPreStartRefusal { reason, detail }).await;
                let mut args =
                    json!({"command":"printf must-not-run", "runon":"linux", "compressed":false});
                args[mode] = json!(true);
                let mut rx =
                    with_bash_timing_for_test(Some(BashTimingForTest::new(Instant::now())), || {
                        deadline_test_call_controlled(
                            &executor,
                            &root,
                            remote_runon_stub,
                            args,
                            Instant::now(),
                            false,
                            true,
                            Arc::new(DispatchPathMetrics::new()),
                            capture_cancel(),
                        )
                    });
                daemon.wait_for_requests("exec.run", 1).await;
                assert!(rx.try_recv().is_err());
                daemon.acceptance_gate().notify_one();
                let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
                    .await
                    .expect("a pre-start refusal must not consume the worker wait budget")
                    .unwrap();
                let response = done.response_for_test();
                assert!(!response.success, "{response:?}");
                assert_eq!(response.data["code"], "remote_unavailable", "{response:?}");
                let task_id = response.data["task_id"].as_str().unwrap();
                assert_eq!(
                    ctx.bash_background()
                        .runon_inputs_captured(task_id, "deadline-session"),
                    Some(false)
                );
                let status = crate::commands::bash_status::handle(
                    &RawRequest {
                        id: "refusal-status".into(),
                        command: "bash_status".into(),
                        session_id: Some("deadline-session".into()),
                        lsp_hints: None,
                        params: json!({"task_id": task_id}),
                    },
                    &ctx,
                );
                assert_eq!(response.data["code"], status.data["code"]);
                assert_eq!(response.data["message"], status.data["message"]);
                assert!(!done
                    .text_for_test()
                    .unwrap()
                    .contains(REMOTE_INPUT_CAPTURE_WARNING));
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_pre_submission_failures_end_subc_worker_wait_promptly() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for unavailable_connection in [false, true] {
            let (daemon, _dir, root, executor, _ctx) =
                capture_fixture_with_claims(Script::Plain, &["unrelated/v1"]).await;
            if unavailable_connection {
                std::fs::remove_file(&daemon.connection()).unwrap();
            }
            let mut rx =
                with_bash_timing_for_test(Some(BashTimingForTest::new(Instant::now())), || {
                    deadline_test_call_controlled(
                        &executor,
                        &root,
                        remote_runon_stub,
                        json!({"command":"printf must-not-run", "runon":"linux", "wait":true}),
                        Instant::now(),
                        false,
                        true,
                        Arc::new(DispatchPathMetrics::new()),
                        capture_cancel(),
                    )
                });
            let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .expect("a capability or connection refusal must end the worker wait")
                .unwrap();
            let response = done.response_for_test();
            assert!(!response.success, "{response:?}");
            assert_eq!(response.data["code"], "remote_unavailable", "{response:?}");
            assert!(
                response.data["message"]
                    .as_str()
                    .unwrap()
                    .contains("command did not run"),
                "{response:?}"
            );
            assert!(!daemon
                .log()
                .lock()
                .unwrap()
                .iter()
                .any(|(_, body)| body["method"] == "exec.run"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_status_is_starting_until_accepted() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) = capture_fixture(Script::GatedAcceptance).await;
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":10000}),
        );
        daemon.wait_for_requests("exec.run", 1).await;
        let launch = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("background runon must reply before Accepted")
            .unwrap();
        let response = launch.response_for_test();
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"].as_str().unwrap().to_owned();
        assert_eq!(response.data["status"], "starting", "{response:?}");
        assert_eq!(response.data["remote_phase"], "submitting", "{response:?}");
        assert!(launch
            .text_for_test()
            .unwrap()
            .contains(REMOTE_ADMISSION_PENDING_NOTE));
        let status = || {
            crate::commands::bash_status::handle(
                &RawRequest {
                    id: "capture-status".into(),
                    command: "bash_status".into(),
                    params: json!({"task_id":task_id}),
                    session_id: Some("deadline-session".into()),
                    lsp_hints: None,
                },
                &ctx,
            )
        };
        let before = status();
        assert_eq!(before.data["status"], "starting", "{before:?}");
        assert_eq!(before.data["phase"], "submitting");
        assert!(before.data["remote_phase_note"]
            .as_str()
            .unwrap()
            .contains("capturing inputs"));
        daemon.acceptance_gate().notify_one();
        wait_for_task_state(&ctx, "runner acceptance", |registry| {
            registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
        })
        .await;
        let after = status();
        assert_eq!(after.data["phase"], "queued");
        assert!(after.data["remote_phase_note"]
            .as_str()
            .unwrap()
            .contains("queued on the runner"));
        assert!(
            rx.try_recv().is_err(),
            "acceptance does not send a second reply"
        );
    }

    #[cfg(unix)]
    async fn capture_interrupt_call(drain: bool) {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) = capture_fixture(Script::GatedAcceptance).await;
        let metrics = Arc::new(DispatchPathMetrics::new());
        let cancel = BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: None,
            scope: None,
            late_results: false,
            ledger_carrier: None,
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        };
        let mut rx =
            with_bash_timing_for_test(Some(BashTimingForTest::new(Instant::now())), || {
                deadline_test_call_controlled(
                    &executor,
                    &root,
                    remote_runon_stub,
                    json!({"command":"uname -s", "runon":"linux", "timeout":10000}),
                    Instant::now(),
                    false,
                    false,
                    metrics.clone(),
                    cancel.clone(),
                )
            });
        daemon.wait_for_requests("exec.run", 1).await;
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        if !drain {
            metrics.held_bash_calls.request_cancel(route, 1);
        }
        let task_id = ctx
            .bash_background()
            .list(0)
            .into_iter()
            .next()
            .unwrap()
            .info
            .task_id;
        let routes = HashMap::from([(
            route,
            super::super::test_support::route_identity(&root, "deadline-session"),
        )]);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(8);
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                if answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, drain)
                    .await
                    .unwrap()
                    == 1
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("capture wait must expose its task to the module loop promptly");
        let frame = writer_rx.recv().await.unwrap().frame;
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert!(body.to_string().contains(&task_id), "{body}");
        if drain {
            cancel.drain.begin(Instant::now() + Duration::from_secs(10));
        } else {
            assert_eq!(body["code"], "cancelled");
            assert_eq!(body["detail"]["task_id"], task_id);
        }
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("capture wait must observe the module-loop claim")
            .unwrap();
        assert!(done.result.is_none(), "module loop owns the only reply");
        assert!(writer_rx.try_recv().is_err(), "one terminal reply per call");
        daemon.acceptance_gate().notify_one();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_keepalive_runon_local_capture_wait_observes_quiet_remote_job() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, _ctx) =
            capture_fixture(Script::GatedAcceptanceThenExit).await;
        let clock = Arc::new(AtomicU64::new(0));
        let origin = Instant::now();
        let (pushes, mut received) = mpsc::unbounded_channel();
        let progress = crate::tool_progress::Progress::with_clock(
            {
                let clock = clock.clone();
                move || origin + Duration::from_millis(clock.load(Ordering::SeqCst))
            },
            move |_| pushes.send(()).is_ok(),
        );
        let cancel = BashWaitCancel {
            keepalive: Some(progress),
            ..capture_cancel()
        };
        let mut done = deadline_test_call_controlled(
            &executor,
            &root,
            remote_runon_stub,
            json!({"command":"uname -s", "runon":"linux", "wait":true, "timeout":30_000}),
            Instant::now(),
            false,
            false,
            Arc::new(DispatchPathMetrics::new()),
            cancel,
        );
        daemon.wait_for_requests("exec.run", 1).await;
        for at in [30_000, 60_000, 90_000, 120_000] {
            clock.store(at, Ordering::SeqCst);
            tokio::time::timeout(Duration::from_secs(5), received.recv())
                .await
                .expect("remote pending-state observation keeps the local call alive")
                .unwrap();
        }
        assert!(done.try_recv().is_err());
        daemon.acceptance_gate().notify_one();
        let completed = tokio::time::timeout(Duration::from_secs(10), done.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.response_for_test().data["exit_code"], 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_client_cancel_releases_task_handle() {
        capture_interrupt_call(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_module_drain_releases_task_handle() {
        capture_interrupt_call(true).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_restart_module_loop_reports_pending_until_accepted() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for background in [false] {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::GatedAcceptance).await;
            let metrics = Arc::new(DispatchPathMetrics::new());
            let cancel = BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            };
            let timing = BashTimingForTest::new(Instant::now());
            let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
                deadline_test_call_controlled(
                    &executor,
                    &root,
                    remote_runon_stub,
                    json!({"command":"uname -s", "runon":"linux", "background":background, "timeout":10000}),
                    Instant::now(),
                    false,
                    false,
                    metrics.clone(),
                    cancel.clone(),
                )
            });
            daemon.wait_for_requests("exec.run", 1).await;
            tokio::time::timeout(Duration::from_secs(5), timing.capture_registered.notified())
                .await
                .expect("capture wait must publish its detach target");
            let task_id = ctx.bash_background().list(0)[0].info.task_id.clone();
            let route = RouteChannel {
                channel: 1,
                epoch: 1,
            };
            let routes = HashMap::from([(
                route,
                super::super::test_support::route_identity(&root, "deadline-session"),
            )]);
            let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(8);
            // Simulate the module's restart deadline: its frame loop must answer
            // even though the capture waiter has not observed the drain yet.
            let expected = stateful_module_drain_reply_for_test(
                ctx.bash_background(),
                &task_id,
                "deadline-session",
                "deadline-call",
                false,
                false,
            );
            let task = ctx.bash_background().test_task(&task_id).unwrap();
            let state = task.test_state().lock().unwrap();
            let no_task_locks =
                aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
            assert_eq!(
                answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, true)
                    .await
                    .unwrap(),
                1
            );
            drop(no_task_locks);
            drop(state);
            let frame = writer_rx.recv().await.unwrap().frame;
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(
                body["structuredContent"]["output"], expected.data["output"],
                "uncaptured run-on drain reply must keep its original text"
            );
            assert_eq!(
                body["content"][0]["text"],
                bash_result_from_response(expected, &Default::default()).text
            );
            assert_eq!(body["structuredContent"]["task_id"], task_id, "{body}");
            assert_eq!(body["structuredContent"]["status"], "starting", "{body}");
            assert!(
                body.to_string().contains(REMOTE_INPUT_CAPTURE_WARNING),
                "{body}"
            );
            let done = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(done.result.is_none(), "the module loop owns the only reply");
            assert!(writer_rx.try_recv().is_err());

            let status = || {
                crate::commands::bash_status::handle(
                    &RawRequest {
                        id: "restart-capture-status".into(),
                        command: "bash_status".into(),
                        params: json!({"task_id":task_id}),
                        session_id: Some("deadline-session".into()),
                        lsp_hints: None,
                    },
                    &ctx,
                )
            };
            let before = status();
            assert_eq!(before.data["status"], "starting", "{before:?}");
            assert_eq!(before.data["phase"], "submitting");
            assert!(
                before.data["output_preview"]
                    .as_str()
                    .unwrap()
                    .contains(REMOTE_INPUT_CAPTURE_WARNING),
                "{before:?}"
            );

            daemon.acceptance_gate().notify_one();
            let claim = drain::BashCallClaim::default();
            let response = Response::success("capture-observer", json!({"task_id":task_id}));
            assert!(
                await_runon_launch_reply(
                    ctx.bash_background().clone(),
                    "deadline-session",
                    &response,
                    Some(Instant::now() + Duration::from_secs(5)),
                    &cancel,
                    &claim,
                    false,
                    None,
                    false,
                    crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
                )
                .await
                .is_none(),
                "Accepted must release the capture wait"
            );
            let after = status();
            assert_eq!(after.data["status"], "running", "{after:?}");
            assert_eq!(after.data["phase"], "queued");
            assert!(!after.data["output_preview"]
                .as_str()
                .unwrap()
                .contains(REMOTE_INPUT_CAPTURE_WARNING));
        }
    }

    /// The module loop answers a held foreground call itself when a drain is
    /// due (see `answer_held_bash_calls_from_module_loop`). Once the runner's
    /// Accepted is recorded, that answer is the drain-detach reply for a live
    /// task: status `running`, without the input-capture warning. The answer
    /// before Accepted is covered by
    /// `runon_capture_restart_module_loop_reports_pending_until_accepted`.
    /// The remote handler is held until Accepted is recorded, so the call
    /// reaches the module loop's held-call table only afterwards.
    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_module_loop_drain_after_accepted_keeps_running_reply() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) =
            capture_fixture(Script::GatedStages { position: 1 }).await;
        // Keep the foreground wait from promoting the call on its own before
        // the module loop answers it.
        ctx.update_config(|config| config.foreground_wait_window_ms = 600_000);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let timing = BashTimingForTest::new(Instant::now());
        let (mut rx, task_id) = held_capture_call_with_metrics(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "timeout":10000}),
            timing.clone(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            metrics.clone(),
            Instant::now(),
        )
        .await;
        wait_for_task_state(&ctx, "Accepted", |registry| {
            registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
        })
        .await;
        BashTimingForTest::release(&timing.result);
        let routes = HashMap::from([(
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            super::super::test_support::route_identity(&root, "deadline-session"),
        )]);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(8);
        tokio::time::timeout(Duration::from_secs(60), async {
            while answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, true)
                .await
                .unwrap()
                == 0
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the foreground call must reach the module loop's held-call table");
        let expected = stateful_module_drain_reply_for_test(
            ctx.bash_background(),
            &task_id,
            "deadline-session",
            "deadline-call",
            false,
            false,
        );
        let frame = writer_rx.recv().await.unwrap().frame;
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(
            body["structuredContent"]["output"], expected.data["output"],
            "accepted run-on drain reply must keep its original text"
        );
        assert_eq!(
            body["content"][0]["text"],
            bash_result_from_response(expected, &Default::default()).text
        );
        assert_eq!(body["structuredContent"]["task_id"], task_id, "{body}");
        assert_eq!(body["structuredContent"]["status"], "running", "{body}");
        assert!(
            !body.to_string().contains(REMOTE_INPUT_CAPTURE_WARNING),
            "{body}"
        );
        assert!(!body.to_string().contains("hasn't confirmed"), "{body}");
        let done = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(done.result.is_none(), "the module loop owns the only reply");
        assert!(writer_rx.try_recv().is_err(), "one terminal reply per call");
        assert!(
            !ctx.bash_background().is_task_terminal(&task_id),
            "the reply described a live task"
        );
        daemon.output_gate().notify_one();
        wait_for_task_state(&ctx, "completed", |registry| {
            daemon.completion_gate().notify_one();
            registry.is_task_terminal(&task_id)
        })
        .await;
    }

    /// Cancellation and an AFT restart each end a foreground capture wait on
    /// their own. No timer competes with them here: the capture deadline is
    /// pushed out to an hour and the foreground window to ten minutes, and the
    /// runner holds Accepted until the test releases it.
    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_cancellation_and_drain_signals_interrupt_wait() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for drain in [false, true] {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::GatedAcceptance).await;
            ctx.update_config(|config| config.foreground_wait_window_ms = 600_000);
            let metrics = Arc::new(DispatchPathMetrics::new());
            let cancel = BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            };
            let mut timing = BashTimingForTest::new(Instant::now());
            Arc::get_mut(&mut timing).unwrap().capture_wait = Some(Duration::from_secs(3600));
            let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
                deadline_test_call_controlled(
                    &executor,
                    &root,
                    remote_runon_stub,
                    json!({"command":"uname -s", "runon":"linux", "background":false, "timeout":10000}),
                    Instant::now(),
                    false,
                    false,
                    metrics,
                    cancel.clone(),
                )
            });
            daemon.wait_for_requests("exec.run", 1).await;
            tokio::time::timeout(
                Duration::from_secs(60),
                timing.capture_registered.notified(),
            )
            .await
            .expect("capture wait must publish its detach target");
            assert!(
                rx.try_recv().is_err(),
                "the foreground capture wait holds the reply"
            );
            let task_id = ctx
                .bash_background()
                .list(0)
                .into_iter()
                .next()
                .unwrap()
                .info
                .task_id;
            if drain {
                cancel.drain.begin(Instant::now() + Duration::from_secs(10));
            } else {
                cancel.connection.cancel();
            }
            let done = tokio::time::timeout(Duration::from_secs(60), rx.recv())
                .await
                .expect("capture wait must observe cancellation and drain signals")
                .unwrap();
            if drain {
                assert_eq!(done.response_for_test().data["task_id"], task_id);
                assert_eq!(done.response_for_test().data["status"], "starting");
                assert_eq!(done.response_for_test().data["phase"], "submitting");
                assert!(done
                    .text_for_test()
                    .unwrap()
                    .contains(REMOTE_INPUT_CAPTURE_WARNING));
            } else {
                assert!(done.result.is_none());
                assert!(
                    ctx.bash_background()
                        .test_take_cancelled_call_notices("deadline-session")
                        .iter()
                        .any(|notice| notice.contains(&task_id)),
                    "cancelled call must hand off the task id"
                );
            }
            daemon.acceptance_gate().notify_one();
        }
    }

    /// A background runon reply keeps local background launch wording and names
    /// the registered task before acceptance, then delivers completion on that id.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_runon_replies_at_registration_before_acceptance() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) =
            capture_fixture(Script::GatedAcceptanceThenExit).await;
        let received_at = Instant::now();
        let timing = BashTimingForTest::new(received_at);
        let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
            deadline_test_call_received(
                &executor,
                &root,
                remote_runon_stub,
                json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":600_000}),
                received_at,
            )
        });
        tokio::time::timeout(Duration::from_secs(5), timing.capture_registered.notified())
            .await
            .expect("task registration must publish its detach target");
        let registered_at = Instant::now();
        let early = tokio::time::timeout(Duration::from_millis(900), rx.recv()).await;
        if early.is_err() {
            daemon.acceptance_gate().notify_one();
            let _ = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
            panic!("background runon must reply within one second of task registration, before Accepted");
        }
        let done = early.unwrap().unwrap();
        assert!(registered_at.elapsed() < Duration::from_secs(1));
        assert!(
            received_at.elapsed() < Duration::from_secs(5),
            "background runon must not wait for the 15-second foreground window"
        );
        let response = done.response_for_test();
        let text = done.text_for_test().unwrap();
        let task_id = response.data["task_id"].as_str().unwrap().to_owned();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "starting", "{response:?}");
        assert_eq!(response.data["remote_phase"], "submitting", "{response:?}");
        assert_eq!(
            response.data["output"].as_str().unwrap(),
            format!(
                "Background task started: {task_id}. A completion reminder will be delivered automatically; don't poll bash_status.\n{REMOTE_ADMISSION_PENDING_NOTE}\n{REMOTE_INPUT_CAPTURE_WARNING}"
            ),
        );
        assert!(!text.contains("Foreground bash didn't finish"), "{text}");
        assert!(text.contains(&task_id), "{text}");
        assert!(text.contains(REMOTE_ADMISSION_PENDING_NOTE), "{text}");
        assert!(text.contains(REMOTE_INPUT_CAPTURE_WARNING), "{text}");
        assert!(ctx
            .bash_background()
            .remote_progress(&task_id, "deadline-session")
            .unwrap()
            .job_id
            .is_none());

        daemon.acceptance_gate().notify_one();
        wait_for_task_state(&ctx, "completed", |registry| {
            registry.is_task_terminal(&task_id)
        })
        .await;
        wait_for_task_state(&ctx, "completion queued", |registry| {
            registry.has_completions_for_session(Some("deadline-session"))
        })
        .await;
        assert!(ctx
            .bash_background()
            .drain_completions_for_session(Some("deadline-session"))
            .iter()
            .any(|completion| completion.task_id == task_id));
    }

    /// A background runon with return_paths still replies at registration with
    /// its task id; the requested files are copied back when the job ends and
    /// its completion lists them.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_runon_with_return_paths_replies_at_once_and_copies_back_at_completion() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, dir, root, executor, ctx) = capture_fixture_with_claims(
            Script::GatedReturnVector("failed-missing"),
            &["exec-remote/v1", "exec-remote-return/v2"],
        )
        .await;
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"make dist", "runon":"linux", "background":true, "timeout":600_000,
                   "return_paths":["dist/hello.txt", "dist/absent.txt"]}),
        );
        daemon.wait_for_requests("exec.run", 1).await;
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("background launch must answer before the runner accepts")
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"].as_str().unwrap().to_owned();
        assert_eq!(response.data["status"], "starting", "{response:?}");
        let hello = dir.path().join("dist/hello.txt");
        assert!(
            !hello.exists(),
            "nothing is copied back before the job ends"
        );
        let run = daemon
            .log()
            .lock()
            .unwrap()
            .iter()
            .find(|(_, body)| body["method"] == "exec.run")
            .map(|(_, body)| body["params"].clone())
            .unwrap();
        assert_eq!(
            run["return_paths"],
            json!(["dist/hello.txt", "dist/absent.txt"])
        );
        assert_eq!(run["return_chunked"], true);

        daemon.acceptance_gate().notify_one();
        wait_for_task_state(&ctx, "completed", |registry| {
            registry.is_task_terminal(&task_id)
        })
        .await;
        wait_for_task_state(&ctx, "completion queued", |registry| {
            registry.has_completions_for_session(Some("deadline-session"))
        })
        .await;
        let completion = ctx
            .bash_background()
            .drain_completions_for_session(Some("deadline-session"))
            .into_iter()
            .find(|completion| completion.task_id == task_id)
            .expect("the task's completion must reach the caller");
        assert_eq!(std::fs::read(&hello).unwrap(), b"hello");
        assert!(!dir.path().join("dist/absent.txt").exists());
        assert!(
            completion.output_preview.contains(
                "Files requested back from the server (return_paths):\n  \
                 dist/hello.txt: returned (5 bytes)\n  \
                 dist/absent.txt: not returned (no such file on the server)"
            ),
            "{}",
            completion.output_preview
        );
    }

    /// A runner refusal after the early launch reply still reaches the caller
    /// through the completion for the task id that reply named.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_runon_refusal_after_reply_is_a_task_completion() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) =
            capture_fixture(Script::GatedAcceptanceThenRefused).await;
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":600_000}),
        );
        daemon.wait_for_requests("exec.run", 1).await;
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("background launch must answer before the runner accepts")
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"].as_str().unwrap().to_owned();
        assert_eq!(response.data["status"], "starting", "{response:?}");
        assert!(done
            .text_for_test()
            .unwrap()
            .contains(REMOTE_ADMISSION_PENDING_NOTE));

        daemon.acceptance_gate().notify_one();
        wait_for_task_state(&ctx, "runner refusal recorded", |registry| {
            registry
                .observed_status(&task_id, "deadline-session", 0)
                .is_some_and(|snapshot| snapshot.remote_refusal.is_some())
        })
        .await;
        wait_for_task_state(&ctx, "refusal completion queued", |registry| {
            registry.has_completions_for_session(Some("deadline-session"))
        })
        .await;
        let completion = ctx
            .bash_background()
            .drain_completions_for_session(Some("deadline-session"))
            .into_iter()
            .find(|completion| completion.task_id == task_id)
            .expect("the refused task's completion must reach the caller");
        assert!(completion
            .status_reason
            .as_deref()
            .is_some_and(|reason| reason.to_ascii_lowercase().contains("unreachable")));
    }

    /// A kill recorded while the background task's worker is still opening
    /// its runner route (before `exec.run` is sent) ends the task there: the
    /// worker checks for the cancellation before dispatch and never submits
    /// the command.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_runon_kill_before_submission_never_dispatches() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) = capture_fixture(Script::GatedRoute).await;
        let mut replies = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "background":true}),
        );
        let reply = tokio::time::timeout(Duration::from_secs(5), replies.recv())
            .await
            .expect("background launch must not wait for route opening")
            .unwrap();
        let task_id = reply.response_for_test().data["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        let killed_id = task_id.clone();
        let kill_ctx = ctx.clone();
        let kill = tokio::task::spawn_blocking(move || {
            crate::commands::bash_kill::handle(
                &RawRequest {
                    id: "kill-before-submit".into(),
                    command: "bash_kill".into(),
                    lsp_hints: None,
                    session_id: Some("deadline-session".into()),
                    params: json!({"task_id":killed_id}),
                },
                &kill_ctx,
            )
        });
        wait_for_task_state(&ctx, "cancel intent before dispatch", |registry| {
            registry
                .test_task(&task_id)
                .unwrap()
                .test_state()
                .lock()
                .unwrap()
                .metadata()
                .remote
                .as_ref()
                .unwrap()
                .cancel_requested
        })
        .await;
        daemon.acceptance_gate().notify_one();
        let killed = tokio::time::timeout(Duration::from_secs(5), kill)
            .await
            .expect("cancelled startup must settle once its connection resolves")
            .unwrap();
        assert_eq!(killed.data["status"], "killed", "{killed:?}");
        assert!(
            !daemon
                .log()
                .lock()
                .unwrap()
                .iter()
                .any(|(_, body)| body["method"] == "exec.run"),
            "a cancellation recorded before submission must prevent exec.run"
        );
    }

    /// Start a background runon whose runner holds admission, and return its
    /// launch reply (the task id, before Accepted) with the caller's transport
    /// deadline.
    #[cfg(unix)]
    async fn background_admission_reply(
        daemon: &aft_engine::test_bridge::bash_remote::remote_wire::Daemon,
        executor: &Arc<Executor>,
        root: &ProjectRootId,
    ) -> (BashDeferredCompletion, Instant) {
        let received = Instant::now();
        let transport_deadline = received + Duration::from_secs(5);
        let budget = crate::blocking_wait::ReplyBudget::new(received, Some(transport_deadline));
        let mut replies = with_bash_timing_for_test(Some(BashTimingForTest::new(received)), || {
            deadline_test_call_owned(
                executor,
                root,
                remote_runon_stub,
                json!({"command":"uname -s", "runon":"linux,4c", "background":true}),
                budget,
                false,
            )
        });
        daemon.wait_for_requests("exec.run", 1).await;
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .expect("background runon must return its task id without waiting for remote admission")
            .unwrap();
        assert!(
            reply.response_for_test().success,
            "{:?}",
            reply.response_for_test()
        );
        assert!(reply.response_for_test().data["task_id"].is_string());
        assert!(
            Instant::now() < transport_deadline,
            "task id must arrive inside the transport budget"
        );
        (reply, transport_deadline)
    }

    #[cfg(unix)]
    fn admission_status(ctx: &AppContext, task_id: &str) -> Response {
        crate::commands::bash_status::handle(
            &RawRequest {
                id: "admission-status".into(),
                command: "bash_status".into(),
                lsp_hints: None,
                session_id: Some("deadline-session".into()),
                params: json!({"task_id":task_id}),
            },
            ctx,
        )
    }

    /// Killing during placement must retain the observation until a job id
    /// arrives. Request-level Cancel only detaches, so only exec.cancel can stop
    /// the job and the runner's terminal can confirm that it never ran.
    #[cfg(unix)]
    #[tokio::test]
    async fn background_runon_remote_cancel_placement_waits_for_id_and_terminal() {
        use aft_engine::test_bridge::bash_remote::remote_wire::{id, Script};
        let (daemon, _dir, root, executor, ctx) = capture_fixture_with_claims(
            Script::PlacementWait { job_id: false },
            &[
                "exec-remote/v1",
                crate::exec_remote::types::PROGRESS_CAPABILITY,
            ],
        )
        .await;
        let (reply, _) = background_admission_reply(&daemon, &executor, &root).await;
        let task_id = reply.response_for_test().data["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if admission_status(&ctx, &task_id).data["remote_phase_note"]
                    .as_str()
                    .is_some_and(|note| note.contains("waiting for a free build host"))
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("placement progress must be visible before killing");
        let killed_id = task_id.clone();
        let kill_ctx = ctx.clone();
        let killed = tokio::time::timeout(
            Duration::from_secs(5),
            tokio::task::spawn_blocking(move || {
                crate::bounded_io::with_budget(
                    Some(crate::bounded_io::Budget::after(Duration::from_millis(250))),
                    || {
                        crate::commands::bash_kill::handle(
                            &RawRequest {
                                id: "kill-placement".into(),
                                command: "bash_kill".into(),
                                lsp_hints: None,
                                session_id: Some("deadline-session".into()),
                                params: json!({"task_id":killed_id}),
                            },
                            &kill_ctx,
                        )
                    },
                )
            }),
        )
        .await
        .expect("kill must return pending inside the caller budget")
        .unwrap();
        assert!(!killed.success, "{killed:?}");
        let pending = killed.data["message"].as_str().unwrap();
        assert!(
            pending.contains("remote cancellation pending"),
            "{killed:?}"
        );
        assert!(pending.contains(&task_id), "{killed:?}");
        assert!(pending.contains("the job may still run"), "{killed:?}");
        assert_eq!(admission_status(&ctx, &task_id).data["status"], "starting");
        assert!(
            daemon.log().lock().unwrap().iter().all(|(header, body)| {
                header.ty != FrameType::Cancel && body["method"] != "exec.cancel"
            }),
            "without an id the observation must remain open, not detach"
        );
        daemon.acceptance_gate().notify_one();
        daemon.wait_for_requests("exec.cancel", 1).await;
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let status = admission_status(&ctx, &task_id);
                if status.data["status"] == "killed" {
                    assert_eq!(status.data["remote_job_id"], id().to_string());
                    assert!(
                        status
                            .data
                            .to_string()
                            .contains("command never started on ck-motor"),
                        "{status:?}"
                    );
                    assert!(
                        !status.data.to_string().contains("outcome unknown"),
                        "{status:?}"
                    );
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the runner must confirm cancellation after acceptance");
        let log = daemon.log().lock().unwrap();
        let cancel = log
            .iter()
            .find(|(_, body)| body["method"] == "exec.cancel")
            .unwrap();
        assert_eq!(cancel.1["params"]["job_id"], id().to_string());
        assert!(log.iter().any(|(_, body)| body["method"] == "exec.attach"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_session_remote_runon_is_unconfirmed_until_the_runner_settles() {
        use aft_engine::test_bridge::bash_remote::remote_wire::{id, Script};
        use cortexkit_role_tool_provider::stop_session::{outcomes, SessionKey};

        let (daemon, _dir, root, executor, ctx) =
            capture_fixture(Script::AcceptedCancelStalls).await;
        let owner = crate::bash_background::TaskIdentity {
            principal: Some("direct".into()),
            harness: "runner".into(),
            session: "deadline-session".into(),
        };
        let mut replies = deadline_test_call(
            &executor,
            &root,
            |request, ctx| {
                let _owner = crate::bash_background::task_identity_scope(Some(
                    crate::bash_background::TaskIdentity {
                        principal: Some("direct".into()),
                        harness: "runner".into(),
                        session: "deadline-session".into(),
                    },
                ));
                remote_runon_stub(request, ctx)
            },
            json!({"command":"uname -s", "description":"Remote fixture task", "runon":"linux", "background":true}),
        );
        let reply = tokio::time::timeout(Duration::from_secs(8), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let task_id = reply.response_for_test().data["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        tokio::time::timeout(Duration::from_secs(5), async {
            while ctx
                .bash_background()
                .runon_inputs_captured(&task_id, "deadline-session")
                != Some(true)
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("runner acceptance");
        let stop = || {
            crate::subc::stop_session::stop_shells(
                executor.clone(),
                ctx.storage_dir(),
                SessionKey::new(
                    owner.principal.as_deref().unwrap(),
                    &owner.harness,
                    &owner.session,
                ),
                crate::bash_background::persistence::unix_millis(),
                tokio::time::Instant::now() + Duration::from_secs(3),
                Vec::new(),
            )
        };
        let report = stop().await;
        assert_eq!(report.items.len(), 1, "{report:?}");
        assert_eq!(report.items[0].id.as_deref(), Some(task_id.as_str()));
        assert_eq!(report.items[0].kind, "remote_build");
        assert_eq!(report.items[0].outcome, outcomes::COULD_NOT_STOP);
        daemon.wait_for_requests("exec.cancel", 1).await;
        assert!(daemon.log().lock().unwrap().iter().any(|(_, body)| {
            body["method"] == "exec.cancel" && body["params"]["job_id"] == id().to_string()
        }));
        daemon.wait_for_requests("exec.attach", 1).await;
        daemon.completion_gate().notify_one();
        tokio::time::timeout(Duration::from_secs(8), async {
            while !ctx.bash_background().is_task_terminal(&task_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("runner terminal");
        assert_eq!(stop().await.items[0].outcome, outcomes::ALREADY_FINISHED);
    }

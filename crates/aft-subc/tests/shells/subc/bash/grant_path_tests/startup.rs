    /// A codemode agent run's shell call as AFT admits it: the run route,
    /// bound under the run's `ephemeral` scope, acts for the head route bound
    /// under the run's parent scope, in the head's session `deadline-session`.
    /// Returns the admitted identity, the call's wait state as the frame loop
    /// builds it from that identity, and the run's and the head's scopes.
    #[cfg(unix)]
    fn codemode_run_call(
        root: &ProjectRootId,
    ) -> (
        RouteIdentity,
        BashWaitCancel,
        subc_protocol::scope::ScopeStamp,
        subc_protocol::scope::ScopeStamp,
    ) {
        use subc_protocol::call_mode::CallMode;
        let owner = json!({"kind":"reserved", "module_id":"prefrontal-core"});
        let head: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
            "owner": owner, "ref": "head-scope", "scope_epoch": 3, "kind": "head",
            "attributes": {"agent_id": "agent-a"}, "owner_authorized": true,
        }))
        .unwrap();
        let run: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({
            "owner": owner, "ref": "run-scope", "scope_epoch": 1, "kind": "ephemeral",
            "attributes": {"agent_id": "agent-a", "run_id": "run-1"},
            "parent": {"owner": owner, "ref": "head-scope", "scope_epoch": 3},
            "parent_state": "linked", "owner_authorized": true,
        }))
        .unwrap();
        let mut head_route = super::super::test_support::route_identity(root, "deadline-session");
        let data = Arc::get_mut(&mut head_route.0).unwrap();
        data.scope = Some(head.clone());
        data.call_mode = CallMode::Classic;
        let mut run_route = super::super::test_support::route_identity(root, "program-session");
        let data = Arc::get_mut(&mut run_route.0).unwrap();
        data.scope = Some(run.clone());
        data.call_mode = CallMode::Codemode;
        let _ = data
            .run_scope
            .set(super::super::run_scope::RunScope::for_test(Some(
                Instant::now() + Duration::from_secs(600),
            )));
        let run_channel = RouteChannel {
            channel: 9,
            epoch: 1,
        };
        let routes = HashMap::from([
            (
                RouteChannel {
                    channel: 1,
                    epoch: 1,
                },
                head_route,
            ),
            (run_channel, run_route),
        ]);
        let body = json!({"name":"bash", "arguments":{}});
        let identity =
            match super::super::codemode::admit(&routes, run_channel, Some(&body), |_| {
                Some(Ok(Default::default()))
            }) {
                super::super::codemode::Admission::Owner(identity) => identity,
                _ => panic!("the run's call must act for its head route"),
            };
        assert_eq!(identity.session, "deadline-session");
        let cancel = BashWaitCancel {
            keepalive: None,
            speech_seed: None,
            run_scope: identity.run_scope.get().cloned(),
            scope: identity.scope.clone(),
            late_results: false,
            ledger_carrier: identity
                .run_owner
                .as_ref()
                .map(|owner| owner.ledger_carrier()),
            connection: PersistentCancelSignal::new(),
            route: PersistentCancelSignal::new(),
            drain: drain::ModuleDrainWindow::default(),
        };
        (identity, cancel, run, head)
    }

    /// Send `arguments` as the codemode run call [`codemode_run_call`] built,
    /// through `dispatch`, and return its launch reply's task id.
    #[cfg(unix)]
    async fn codemode_background_launch(
        executor: &Arc<Executor>,
        root: &ProjectRootId,
        dispatch: DispatchFn,
        arguments: Value,
        identity: &RouteIdentity,
        cancel: &BashWaitCancel,
    ) -> String {
        let mut replies = {
            let _identity = super::secret_consent::SecretIdentityGuard::install(identity.clone());
            with_bash_timing_for_test(Some(BashTimingForTest::new(Instant::now())), || {
                deadline_test_call_controlled(
                    executor,
                    root,
                    dispatch,
                    arguments,
                    Instant::now(),
                    false,
                    false,
                    Arc::new(DispatchPathMetrics::new()),
                    cancel.clone(),
                )
            })
        };
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .expect("a background launch answers at once")
            .unwrap();
        let response = reply.response_for_test();
        assert!(response.success, "{response:?}");
        assert!(
            reply
                .text_for_test()
                .unwrap()
                .starts_with("Background task started"),
            "{:?}",
            reply.text_for_test()
        );
        response.data["task_id"].as_str().unwrap().to_owned()
    }

    /// What a codemode program's end does once it has its launch reply: the
    /// run route closes, which cancels the route's signal, and the daemon then
    /// confirms the run scope ended, which kills that scope's tasks exactly as
    /// `scope_describe` does on a confirmed end.
    #[cfg(unix)]
    async fn end_codemode_run(
        ctx: &AppContext,
        cancel: &BashWaitCancel,
        run: &subc_protocol::scope::ScopeStamp,
    ) {
        cancel.route.cancel();
        let registry = ctx.bash_background().clone();
        let run = run.clone();
        tokio::time::timeout(
            Duration::from_secs(60),
            tokio::task::spawn_blocking(move || registry.kill_scope(&run)),
        )
        .await
        .expect("the run's scope-end kill finished")
        .unwrap();
    }

    /// The real bash handler, run in the configured project root.
    #[cfg(unix)]
    fn local_bash_stub(mut req: RawRequest, ctx: &AppContext) -> Response {
        req.params
            .as_object_mut()
            .unwrap()
            .entry("workdir")
            .or_insert_with(|| json!(ctx.config().project_root));
        crate::commands::bash::handle(&req, ctx)
    }

    #[cfg(unix)]
    fn local_codemode_fixture() -> (
        tempfile::TempDir,
        ProjectRootId,
        Arc<Executor>,
        Arc<AppContext>,
    ) {
        let (dir, root) = super::super::test_support::test_root("codemode-background");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.experimental_bash_background = true;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        (dir, root, executor, ctx)
    }

    /// The task's status as its owner (the head's session) reads it.
    #[cfg(unix)]
    fn owner_status(ctx: &AppContext, task_id: &str) -> crate::bash_background::BgTaskInfo {
        ctx.bash_background()
            .observed_status(task_id, "deadline-session", 0)
            .expect("the head's session reads the program's task")
            .info
    }

    /// The completion the head's session receives for `task_id`.
    #[cfg(unix)]
    async fn owner_completion(
        ctx: &AppContext,
        task_id: &str,
    ) -> crate::bash_background::registry::BgCompletion {
        wait_for_task_state(ctx, "completion queued for the head", |registry| {
            registry.has_completions_for_session(Some("deadline-session"))
        })
        .await;
        ctx.bash_background()
            .drain_completions_for_session(Some("deadline-session"))
            .into_iter()
            .find(|completion| completion.task_id == task_id)
            .expect("the task's completion must reach the head the program ran for")
    }

    /// A codemode program usually returns right after starting a background
    /// command. Its run route closing and its run scope's confirmed end must
    /// not stop that command: it finishes on its own and its completion
    /// reaches the head the program ran for.
    #[cfg(unix)]
    #[tokio::test]
    async fn codemode_background_task_outlives_its_run_and_wakes_its_head() {
        let (dir, root, executor, ctx) = local_codemode_fixture();
        let (identity, cancel, run, _) = codemode_run_call(&root);
        let release = dir.path().join("release");
        let command = format!(
            "{}; echo finished",
            crate::test_gate::gate(&format!("'{}'", release.display()), "sleep 0.05")
        );
        let task_id = codemode_background_launch(
            &executor,
            &root,
            local_bash_stub,
            json!({"command":command, "background":true, "timeout":60_000}),
            &identity,
            &cancel,
        )
        .await;
        end_codemode_run(&ctx, &cancel, &run).await;
        let info = owner_status(&ctx, &task_id);
        assert_eq!(
            info.status,
            crate::protocol::BgTaskStatus::Running,
            "the run's end must not stop the head's background task: {info:?}"
        );
        std::fs::write(&release, "").unwrap();
        wait_for_task_state(&ctx, "finished", |registry| {
            registry.is_task_terminal(&task_id)
        })
        .await;
        assert_eq!(
            owner_status(&ctx, &task_id).status,
            crate::protocol::BgTaskStatus::Completed
        );
        let completion = owner_completion(&ctx, &task_id).await;
        assert_eq!(completion.exit_code, Some(0));
    }

    /// A codemode program's background task belongs to the head, so the
    /// head's own confirmed scope end still stops it.
    #[cfg(unix)]
    #[tokio::test]
    async fn codemode_background_task_ends_with_its_heads_scope() {
        let (_dir, root, executor, ctx) = local_codemode_fixture();
        let (identity, cancel, _, head) = codemode_run_call(&root);
        let task_id = codemode_background_launch(
            &executor,
            &root,
            local_bash_stub,
            json!({"command":"sleep 30", "background":true, "timeout":60_000}),
            &identity,
            &cancel,
        )
        .await;
        let registry = ctx.bash_background().clone();
        tokio::task::spawn_blocking(move || registry.kill_scope(&head))
            .await
            .unwrap();
        let info = owner_status(&ctx, &task_id);
        assert_eq!(info.status, crate::protocol::BgTaskStatus::Killed);
        assert_eq!(
            info.status_reason.as_deref(),
            Some(crate::bash_background::registry::SCOPE_REVOKED_REASON)
        );
    }

    /// The `runon` form of [`codemode_background_task_outlives_its_run_and_wakes_its_head`],
    /// with the run ending before the build server accepts the job (its
    /// submission is still in flight) and after it has. Neither must cancel
    /// the job: it runs to its end and its completion reaches the head.
    #[cfg(unix)]
    #[tokio::test]
    async fn codemode_background_runon_outlives_its_run_before_and_after_acceptance() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for accepted_first in [false, true] {
            let script = if accepted_first {
                Script::GatedStages { position: 1 }
            } else {
                Script::GatedAcceptanceThenExit
            };
            let (daemon, _dir, root, executor, ctx) = capture_fixture(script).await;
            let (identity, cancel, run, _) = codemode_run_call(&root);
            let task_id = codemode_background_launch(
                &executor,
                &root,
                remote_runon_stub,
                json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":600_000}),
                &identity,
                &cancel,
            )
            .await;
            daemon.wait_for_requests("exec.run", 1).await;
            if accepted_first {
                wait_for_task_state(&ctx, "Accepted", |registry| {
                    registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
                })
                .await;
            } else {
                assert!(
                    ctx.bash_background()
                        .remote_progress(&task_id, "deadline-session")
                        .unwrap()
                        .job_id
                        .is_none(),
                    "the runner has not accepted the job yet"
                );
            }
            end_codemode_run(&ctx, &cancel, &run).await;
            let remote = ctx
                .bash_background()
                .test_task(&task_id)
                .unwrap()
                .test_state()
                .lock()
                .unwrap()
                .metadata()
                .remote
                .clone()
                .unwrap();
            assert!(
                !remote.cancel_requested,
                "accepted_first={accepted_first}: the run's end must not cancel the head's job"
            );
            assert!(!ctx.bash_background().is_task_terminal(&task_id));
            daemon.acceptance_gate().notify_one();
            daemon.output_gate().notify_one();
            daemon.completion_gate().notify_one();
            wait_for_task_state(&ctx, "finished", |registry| {
                registry.is_task_terminal(&task_id)
            })
            .await;
            let info = owner_status(&ctx, &task_id);
            assert_eq!(
                info.status,
                crate::protocol::BgTaskStatus::Completed,
                "accepted_first={accepted_first}: {info:?}"
            );
            assert!(
                !daemon
                    .log()
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(header, body)| header.ty == FrameType::Cancel
                        || body["method"] == "exec.cancel"),
                "accepted_first={accepted_first}: nothing may cancel the job"
            );
            let completion = owner_completion(&ctx, &task_id).await;
            assert_eq!(completion.exit_code, Some(0));
        }
    }

    /// A runner that is slow to accept a job must not hold a foreground call
    /// past its foreground window. The call's `timeout` is ten minutes, so the
    /// wait for the runner's acceptance alone would last a full minute; only
    /// the one-second window may end it. The reply must carry the task id, say
    /// the job awaits admission and must not be rerun, and the job's later
    /// completion must arrive on that same task as a background completion.
    #[cfg(unix)]
    #[tokio::test]
    async fn foreground_runon_replies_within_its_window_when_admission_is_slow() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) =
            capture_fixture(Script::GatedAcceptanceThenExit).await;
        ctx.update_config(|config| config.foreground_wait_window_ms = 1_000);
        let received = Instant::now();
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "timeout":600_000}),
        );
        let done = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("a foreground runon call must answer at its window, not at runner admission")
            .unwrap();
        let waited = received.elapsed();
        assert!(
            waited >= Duration::from_secs(1),
            "the foreground call replied early after {waited:?}"
        );
        assert!(
            waited < Duration::from_secs(5),
            "the reply took {waited:?}, past the one-second window"
        );
        let response = done.response_for_test();
        let text = done.text_for_test().unwrap();
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"].as_str().unwrap().to_owned();
        assert_eq!(response.data["status"], "starting", "{response:?}");
        assert_eq!(response.data["remote_phase"], "submitting", "{response:?}");
        assert_eq!(
            response.data["output"].as_str().unwrap(),
            format!(
                "Foreground bash didn't finish within 1s and was promoted to background: {task_id}. A completion reminder will be delivered automatically; use bash_status({{ taskId: \"{task_id}\" }}) to inspect output or bash_kill({{ taskId: \"{task_id}\" }}) to terminate.\n{REMOTE_ADMISSION_PENDING_NOTE}\n{REMOTE_INPUT_CAPTURE_WARNING}"
            ),
        );
        assert!(text.contains(&task_id), "{text}");
        assert!(text.contains(REMOTE_ADMISSION_PENDING_NOTE), "{text}");
        assert!(text.contains(REMOTE_INPUT_CAPTURE_WARNING), "{text}");
        assert!(
            ctx.bash_background()
                .remote_progress(&task_id, "deadline-session")
                .unwrap()
                .job_id
                .is_none(),
            "the reply must come before the runner accepted the job"
        );

        daemon.acceptance_gate().notify_one();
        wait_for_task_state(&ctx, "completed", |registry| {
            registry.is_task_terminal(&task_id)
        })
        .await;
        assert_eq!(
            ctx.bash_background()
                .observed_status(&task_id, "deadline-session", 0)
                .unwrap()
                .info
                .status,
            crate::protocol::BgTaskStatus::Completed
        );
        wait_for_task_state(&ctx, "completion queued", |registry| {
            registry.has_completions_for_session(Some("deadline-session"))
        })
        .await;
        assert!(
            ctx.bash_background()
                .drain_completions_for_session(Some("deadline-session"))
                .iter()
                .any(|completion| completion.task_id == task_id),
            "the promoted task must deliver its completion on the task id the reply named"
        );
    }

    /// A remote job the runner accepts and finishes inside the foreground
    /// window answers inline with its result, exactly like a fast local
    /// command: no promotion, no capture warning, no background completion.
    #[cfg(unix)]
    #[tokio::test]
    async fn fast_foreground_runon_answers_inline_without_promotion() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (_daemon, _dir, root, executor, ctx) = capture_fixture(Script::Plain).await;
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "timeout":600_000}),
        );
        let done = tokio::time::timeout(Duration::from_secs(14), rx.recv())
            .await
            .expect("a fast remote job must answer inside the 15-second window")
            .unwrap();
        let response = done.response_for_test();
        let text = done.text_for_test().unwrap();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "completed", "{response:?}");
        assert!(!text.contains("promoted to background"), "{text}");
        assert!(!text.contains(REMOTE_ADMISSION_PENDING_NOTE), "{text}");
        assert!(!text.contains(REMOTE_INPUT_CAPTURE_WARNING), "{text}");
        let task_id = response.data["task_id"].as_str().unwrap();
        assert!(
            !ctx.bash_background()
                .drain_completions_for_session(Some("deadline-session"))
                .iter()
                .any(|completion| completion.task_id == task_id),
            "an inline result must not also arrive as a background completion"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_refusal_preserves_existing_error() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (_daemon, _dir, root, executor, ctx) = capture_fixture(Script::KnownRefused).await;
        let timing = BashTimingForTest::new(Instant::now());
        let (mut rx, task_id) = held_capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "timeout":600_000}),
            timing.clone(),
            capture_cancel(),
        )
        .await;
        wait_for_task_state(&ctx, "refusal saved before reply", |registry| {
            registry
                .runon_launch_state(&task_id, "deadline-session")
                .is_some_and(|launch| {
                    launch
                        .terminal
                        .is_some_and(|snapshot| snapshot.remote_refusal.is_some())
                })
        })
        .await;
        wait_for_task_state(&ctx, "canonical uncaptured drain reply", |registry| {
            registry
                .drain_reply_cache(&task_id, "deadline-session")
                .snapshot()
                .uncaptured_terminal
                .is_some()
        })
        .await;
        let expected = stateful_module_drain_reply_for_test(
            ctx.bash_background(),
            &task_id,
            "deadline-session",
            "cached-refusal",
            false,
            false,
        );
        let task = ctx.bash_background().test_task(&task_id).unwrap();
        {
            let _state = task.test_state().lock().unwrap();
            let _no_task_locks =
                aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
            let cached = ctx
                .bash_background()
                .drain_reply_cache(&task_id, "deadline-session")
                .snapshot();
            let terminal = cached.uncaptured_terminal.unwrap();
            let terminal = crate::commands::bash_orchestrate::foreground_result_response(
                "",
                (*terminal).clone(),
            );
            assert_eq!(
                terminal.data, expected.data,
                "uncaptured drain must reuse the canonical terminal diagnostics"
            );
            assert_eq!(terminal.success, expected.success);
        }
        assert!(
            rx.try_recv().is_err(),
            "dispatch holds the reply until refusal is saved"
        );
        BashTimingForTest::release(&timing.result);
        let done = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "remote_unavailable");
        assert_eq!(response.data["message"], "runon refused: remote refused: unreachable; command was not run; retry on the same platform; remote job 0192a64a-1234-7000-8000-000000000001");
        assert!(response.data["task_id"].as_str().is_some());
    }

    /// The runner connection drops before `Accepted`, so the worker settles
    /// the task as outcome unknown. A background call can already have returned its
    /// task ID with the pending-capture warning; a foreground call waits for and
    /// reports the saved outcome directly.
    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_connection_drop_before_accepted_reports_outcome_unknown() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for background in [true, false] {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::DropBeforeAccepted).await;
            let mut rx = capture_call(
                &executor,
                &root,
                json!({"command":"uname -s", "runon":"linux", "background":background, "timeout":10000}),
            );
            daemon.wait_for_requests("exec.run", 1).await;
            let done = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .expect("the launch must answer without waiting for the capture deadline")
                .unwrap();
            let response = done.response_for_test();
            let text = done.text_for_test().unwrap();
            let task_id = response.data["task_id"].as_str().unwrap().to_owned();
            if response.data["status"] == "starting" {
                assert!(
                    background,
                    "only a background call may hand off a live task"
                );
                assert_eq!(response.data["phase"], "submitting", "{response:?}");
                assert!(text.contains(REMOTE_ADMISSION_PENDING_NOTE), "{text}");
                assert!(text.contains(REMOTE_INPUT_CAPTURE_WARNING), "{text}");
            } else {
                assert_eq!(response.data["status"], "fate_unknown", "{response:?}");
                assert_ne!(response.data["phase"], "submitting", "{response:?}");
                assert!(!text.contains(REMOTE_INPUT_CAPTURE_WARNING), "{text}");
                assert!(
                text.contains("remote outcome unknown; the remote job could not affect this machine or the network, so rerunning is safe"),
                "{text}"
            );
            }
            wait_for_task_state(&ctx, "remote outcome unknown", |registry| {
                registry
                    .observed_status(&task_id, "deadline-session", 0)
                    .is_some_and(|snapshot| {
                        snapshot.info.status == crate::protocol::BgTaskStatus::FateUnknown
                    })
            })
            .await;
            assert_eq!(
                ctx.bash_background()
                    .observed_status(&task_id, "deadline-session", 0)
                    .unwrap()
                    .info
                    .status,
                crate::protocol::BgTaskStatus::FateUnknown
            );
        }
    }

    /// A deadline or drain can form the launch reply before terminal output
    /// rendering finishes. Hold that rendering so the reply must get the saved
    /// unknown-outcome advice from the same publication as the terminal status.
    #[cfg(unix)]
    #[test]
    fn runon_capture_cached_unknown_reply_before_terminal_render_keeps_advice() {
        let fixture =
            aft_engine::test_bridge::bash_remote::remote_support::uncaptured_unknown_before_render_for_test();
        let task_id = &fixture.task().task_id();
        let launch = Response::success(
            "cached-unknown",
            json!({"task_id": task_id, "status": "starting", "output": ""}),
        );
        // The worker is held after metadata publication but before the canonical
        // output cache is built; no task or artifact reads may rescue this reply.
        let _state = fixture.task().test_state().lock().unwrap();
        let _no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
        for background in [false, true] {
            let reply = cached_runon_launch_reply(
                &fixture.registry(),
                task_id,
                "session",
                &launch,
                background,
            )
            .unwrap();
            let result = bash_result_from_response(reply, &Default::default());
            assert_eq!(result.response.data["status"], "fate_unknown");
            assert!(
                result.text.contains("remote outcome unknown; the remote job could not affect this machine or the network, so rerunning is safe"),
                "{}",
                result.text
            );
            assert!(!result.text.contains(REMOTE_INPUT_CAPTURE_WARNING));
            assert!(result.text.ends_with(&format!("[task {task_id}]")));
        }
    }

    /// A ready reply finalized while its task looked live can turn out to
    /// describe a task that finished before the runner sent Accepted. Its
    /// replacement shows the saved outcome but keeps what finalization added:
    /// the trailing status text, the background completions it drained, and
    /// the formatted body as the text's prefix, so the repeat breaker still
    /// places its reminder before that trailing text. The finished result is
    /// acknowledged, as finalization does for a finished reply.
    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_ready_reply_swap_keeps_finalization() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, dir, root, executor, ctx) = capture_fixture(Script::DropBeforeAccepted).await;
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":10000}),
        );
        daemon.wait_for_requests("exec.run", 1).await;
        let launched = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let task_id = launched.response_for_test().data["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        wait_for_task_state(&ctx, "fate-unknown task", |registry| {
            registry
                .observed_status(&task_id, "deadline-session", 0)
                .is_some_and(|snapshot| {
                    snapshot.info.status == crate::protocol::BgTaskStatus::FateUnknown
                })
        })
        .await;
        wait_for_task_state(&ctx, "background completion queued", |registry| {
            registry.has_completions_for_session(Some("deadline-session"))
        })
        .await;
        assert_eq!(
            ctx.bash_background()
                .observed_status(&task_id, "deadline-session", 0)
                .unwrap()
                .info
                .status,
            crate::protocol::BgTaskStatus::FateUnknown
        );
        assert!(ctx
            .bash_background()
            .has_completions_for_session(Some("deadline-session")));

        let args = json!({"command":"uname -s"});
        let format_context =
            crate::subc_format::FormatContext::from_tool_call("bash", &args, dir.path());
        let completions = json!([{"task_id":"earlier-task", "status":"completed"}]);
        let live = Response::success(
            "ready-reply",
            json!({
                "output": "Command moved to the background",
                "task_id": task_id,
                "status": "running",
                "bg_completions": completions,
            }),
        );
        let additions = "[AFT E1 W2 | T0]";
        let live_text = format!(
            "{}\n\n{additions}",
            crate::subc_format::format_response_with_context("bash", &live, &format_context)
        );
        let swapped = recheck_runon_capture(
            ToolCallResult {
                text: live_text,
                response: live,
            },
            &ctx,
            &task_id,
            "deadline-session",
            &format_context,
        )
        .await;
        assert_eq!(
            swapped.response.data["status"], "fate_unknown",
            "{:?}",
            swapped.response
        );
        assert_eq!(swapped.response.data["bg_completions"], completions);
        let body = crate::subc_format::format_response_with_context(
            "bash",
            &swapped.response,
            &format_context,
        );
        assert!(swapped.text.starts_with(&body), "{}", swapped.text);
        assert!(swapped.text.ends_with(additions), "{}", swapped.text);
        assert!(
            swapped.text.contains("rerunning is safe"),
            "{}",
            swapped.text
        );
        assert!(!swapped.text.contains("moved to the background"));
        assert!(!swapped.text.contains(REMOTE_INPUT_CAPTURE_WARNING));
        assert!(
            !ctx.bash_background()
                .drain_completions_for_session(Some("deadline-session"))
                .iter()
                .any(|completion| completion.task_id == task_id),
            "the finished result was delivered in the reply"
        );

        // Two earlier identical calls, a minute ago, so this third one is steered
        // without the test waiting out the breaker's minimum span. They use
        // their own session: the launch above was already observed in
        // "deadline-session", and the breaker measures from that first call.
        let call = crate::response_finalize::repeat_breaker::RepeatCall::new("bash", &args);
        let earlier = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
        for _ in 0..2 {
            ctx.repeat_breaker()
                .observe_at("repeat-session", &call, 0, earlier);
        }
        let repeat = crate::run_tool_call::RepeatObservation::for_agent_call(
            "repeat-session",
            "bash",
            &args,
            false,
            false,
            false,
        );
        let text = observe_completed_bash_result(swapped, &ctx, &format_context, repeat).text;
        let reminder = text
            .find("<system-reminder>")
            .unwrap_or_else(|| panic!("the third identical call must be steered: {text}"));
        assert!(text.starts_with(&body), "{text}");
        assert!(text.ends_with(additions), "{text}");
        assert!(reminder < text.len() - additions.len(), "{text}");
    }

    /// A background launch answers at task registration. If the runner has
    /// already accepted the command, its reply is the ordinary launch response;
    /// otherwise the task id and pending-capture warning arrive first. In either
    /// ordering, a later result belongs to the same task.
    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_accepted_then_completed_keeps_launch_reply() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let args =
            json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":10000});

        // Keep the runner behind its gate until the pending launch reply is checked.
        let (daemon, _dir, root, executor, ctx) =
            capture_fixture(Script::GatedAcceptanceThenExit).await;
        let mut rx = capture_call(&executor, &root, args.clone());
        let done = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .expect("an accepted launch must answer")
            .unwrap();
        let task_id = done.response_for_test().data["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        assert_eq!(
            ctx.bash_background()
                .runon_inputs_captured(&task_id, "deadline-session"),
            Some(false),
            "the acceptance gate keeps the launch reply pending"
        );
        let response = done.response_for_test();
        let text = done.text_for_test().unwrap();
        assert_eq!(response.data["status"], "starting", "{response:?}");
        assert_eq!(response.data["remote_phase"], "submitting", "{response:?}");
        assert!(text.contains(REMOTE_ADMISSION_PENDING_NOTE), "{text}");
        assert!(text.contains(REMOTE_INPUT_CAPTURE_WARNING), "{text}");
        assert!(
            !ctx.bash_background().is_task_terminal(&task_id),
            "the runner has not accepted or completed the task"
        );
        daemon.acceptance_gate().notify_one();
        wait_for_task_state(&ctx, "runner accepted", |registry| {
            registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
        })
        .await;
        wait_for_task_state(&ctx, "completed", |registry| {
            registry.is_task_terminal(&task_id)
        })
        .await;
        assert_eq!(
            ctx.bash_background()
                .observed_status(&task_id, "deadline-session", 0)
                .unwrap()
                .info
                .status,
            crate::protocol::BgTaskStatus::Completed
        );

        // The launch reply is decided only after the job has finished.
        let (_daemon, _dir, root, executor, ctx) = capture_fixture(Script::Plain).await;
        let timing = BashTimingForTest::new(Instant::now());
        let (mut rx, task_id) = held_capture_call(
            &executor,
            &root,
            args,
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
        )
        .await;
        wait_for_task_state(&ctx, "runner accepted", |registry| {
            registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
        })
        .await;
        wait_for_task_state(&ctx, "completed", |registry| {
            registry.is_task_terminal(&task_id)
        })
        .await;
        assert!(rx.try_recv().is_err(), "the held dispatch holds the reply");
        BashTimingForTest::release(&timing.result);
        let done = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .expect("the released launch must answer")
            .unwrap();
        // Acceptance and completion were observed before releasing the dispatch.
        assert_launch_reply(
            &done,
            &task_id,
            "reply after completion",
            ReplyDecided::AfterAcceptance,
        );
        assert_eq!(
            ctx.bash_background()
                .observed_status(&task_id, "deadline-session", 0)
                .unwrap()
                .info
                .status,
            crate::protocol::BgTaskStatus::Completed
        );
    }

    /// A saturated blocking pool must not turn an already accepted launch back
    /// into a pending launch. The dispatch stays held while the reply is chosen.
    #[cfg(unix)]
    #[test]
    fn runon_capture_accepted_reply_does_not_queue_for_blocking_pool() {
        assert_capture_reply_without_blocking_pool(false);
    }

    #[cfg(unix)]
    #[test]
    fn runon_capture_refused_reply_does_not_queue_for_blocking_pool() {
        assert_capture_reply_without_blocking_pool(true);
    }

    #[cfg(unix)]
    fn assert_capture_reply_without_blocking_pool(refused: bool) {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                use aft_engine::test_bridge::bash_remote::remote_wire::Script;
                for (background, expire_read) in [(true, false), (false, false), (false, true)] {
                    let script = if refused { Script::AcceptedThenRefused } else { Script::Plain };
                    let (_daemon, _dir, root, executor, ctx) = capture_fixture(script).await;
                    let timing = BashTimingForTest::new(Instant::now());
                    let cancel = BashWaitCancel { keepalive: None, speech_seed: None, run_scope: None,
                    scope: None,
                    late_results: false,
                    ledger_carrier: None,
                    connection: PersistentCancelSignal::new(),
                    route: PersistentCancelSignal::new(),
                    drain: drain::ModuleDrainWindow::default(), };
                    let (mut rx, task_id) = held_capture_call(
                        &executor,
                        &root,
                        json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":10000}),
                        timing.clone(),
                        cancel.clone(),
                    )
                    .await;
                    wait_for_task_state(&ctx, "Accepted and terminal", |registry| {
                        registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
                            && registry.is_task_terminal(&task_id)
                    })
                    .await;

                    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
                    let (release_tx, release_rx) = std::sync::mpsc::channel();
                    let blocker = tokio::task::spawn_blocking(move || {
                        entered_tx.send(()).unwrap();
                        release_rx.recv_timeout(Duration::from_secs(60)).unwrap();
                    });
                    entered_rx.await.unwrap();
                    let task = ctx.bash_background().test_task(&task_id).unwrap();
                    let state = task.test_state().lock().unwrap();
                    let pending = with_capture_warning(&Response::success(
                        "queued-observation", json!({"task_id":task_id, "status":"running"}),
                    ));
                    let reply = await_runon_launch_reply(
                        ctx.bash_background().clone(), "deadline-session", &pending,
                        Some(if expire_read { Instant::now() - Duration::from_secs(2) } else { Instant::now() + Duration::from_secs(60) }), &cancel,
                        &drain::BashCallClaim::default(), false,
                        (!background && !expire_read).then(Instant::now), background,
                        crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
                    ).await;
                    drop(state);
                    release_tx.send(()).unwrap();
                    blocker.await.unwrap();
                    BashTimingForTest::release(&timing.result);
                    let _ = tokio::time::timeout(Duration::from_secs(60), rx.recv()).await.unwrap();
                    if !background && !refused {
                        assert!(reply.is_none(), "accepted foreground calls keep waiting: {reply:?}");
                        continue;
                    }
                    let reply = reply.unwrap();
                    if refused {
                        assert!(!reply.success, "a saved refusal must win: {reply:?}");
                        assert_eq!(reply.data["code"], "remote_unavailable");
                    } else {
                        assert_eq!(reply.data["status"], "running", "accepted launch: {reply:?}");
                        assert!(reply.data["remote_job_id"].is_string(), "{reply:?}");
                        assert_ne!(reply.data["remote_phase"], "submitting", "{reply:?}");
                    }
                    assert!(!reply.data.to_string().contains(REMOTE_INPUT_CAPTURE_WARNING), "{reply:?}");
                }
            });
    }

    /// This test checks launch replies after the input-capture wait ends once
    /// the runner has accepted the job. Hold dispatch and startup handoff until
    /// acceptance is observed, except for the explicitly gated pending case.
    /// A completed job still returns its task handle, not the finished result.
    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_wait_ended_after_accepted_keeps_launch_reply() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for drain_ends_wait in [true, false] {
            for finished in [false, true] {
                let case = format!(
                    "{} after Accepted, job {}",
                    if drain_ends_wait {
                        "module drain"
                    } else {
                        "expired capture deadline"
                    },
                    if finished { "finished" } else { "running" }
                );
                let gate_acceptance_after_deadline = !drain_ends_wait && finished;
                let script = if gate_acceptance_after_deadline {
                    Script::GatedAcceptanceThenExit
                } else if finished {
                    Script::Plain
                } else {
                    Script::GatedStages { position: 1 }
                };
                let (daemon, _dir, root, executor, ctx) = capture_fixture(script).await;
                let mut timing = BashTimingForTest::new(Instant::now());
                if !drain_ends_wait {
                    Arc::get_mut(&mut timing).unwrap().capture_wait =
                        Some(Duration::from_millis(1));
                }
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
                let received_at = if gate_acceptance_after_deadline {
                    Instant::now() - Duration::from_secs(2)
                } else {
                    Instant::now()
                };
                let (mut rx, task_id) = held_capture_call_with_metrics(
                &executor,
                &root,
                json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":10000}),
                timing.clone(),
                cancel.clone(),
                Arc::new(DispatchPathMetrics::new()),
                received_at,
            )
            .await;
                if gate_acceptance_after_deadline {
                    // Keep Accepted behind the runner gate until the 1 ms deadline reply is sent.
                    daemon.wait_for_requests("exec.run", 1).await;
                    assert_eq!(
                        ctx.bash_background()
                            .runon_inputs_captured(&task_id, "deadline-session"),
                        Some(false),
                        "the runner remains behind its acceptance gate after the capture deadline"
                    );
                    assert!(
                        Instant::now() >= received_at + Duration::from_millis(1),
                        "the one-millisecond capture deadline must expire before Accepted"
                    );
                    tokio::time::timeout(Duration::from_secs(5), timing.startup.armed.notified())
                        .await
                        .expect("startup handoff must be waiting for its test gate");
                    timing.startup.fire.notify_one();
                    let done = tokio::time::timeout(Duration::from_secs(5), rx.recv())
                        .await
                        .expect("the expired capture deadline must answer before Accepted")
                        .unwrap();
                    assert_eq!(
                        ctx.bash_background()
                            .runon_inputs_captured(&task_id, "deadline-session"),
                        Some(false),
                        "the reply is selected while the runner is still gated"
                    );
                    daemon.acceptance_gate().notify_one();
                    wait_for_task_state(&ctx, "Accepted and completed", |registry| {
                        registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
                            && registry.is_task_terminal(&task_id)
                    })
                    .await;
                    BashTimingForTest::release(&timing.result);
                    // The reply was selected before acceptance, so its starting status is accurate.
                    assert_launch_reply(&done, &task_id, &case, ReplyDecided::BeforeAcceptance);
                    assert_eq!(done.response_for_test().data["status"], "starting");
                    continue;
                }

                wait_for_task_state(&ctx, "Accepted", |registry| {
                    registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
                        && (!finished || registry.is_task_terminal(&task_id))
                })
                .await;
                if drain_ends_wait {
                    cancel.drain.begin(Instant::now() + Duration::from_secs(60));
                }
                BashTimingForTest::release(&timing.result);
                let done = tokio::time::timeout(Duration::from_secs(60), rx.recv())
                    .await
                    .expect("the released launch must answer")
                    .unwrap();
                // Only the accepted cases reach this assertion. Their startup
                // timer and dispatch stayed held until Accepted was observed.
                assert_launch_reply(&done, &task_id, &case, ReplyDecided::AfterAcceptance);
                if !finished {
                    daemon.output_gate().notify_one();
                    wait_for_task_state(&ctx, "completed", |registry| {
                        daemon.completion_gate().notify_one();
                        registry.is_task_terminal(&task_id)
                    })
                    .await;
                }
            }
        }
    }

    /// A runner can accept a job (the inputs are captured) and then refuse it
    /// before it starts. The command never ran, so the launch reply must be
    /// that refusal error, not the ordinary `running` launch reply, however
    /// the capture wait ends: a module drain decides the reply without waiting
    /// for the worker to settle, and an expired capture deadline decides it
    /// from whatever state is saved by then. The remote handler is held until
    /// the refusal is recorded, so the reply is decided only afterwards.
    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_wait_ended_after_accepted_then_refused_reports_refusal() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for drain_ends_wait in [true, false] {
            let case = if drain_ends_wait {
                "module drain after Accepted then refusal"
            } else {
                "expired capture deadline after Accepted then refusal"
            };
            let (_daemon, _dir, root, executor, ctx) =
                capture_fixture(Script::AcceptedThenRefused).await;
            let mut timing = BashTimingForTest::new(Instant::now());
            if !drain_ends_wait {
                // The capture deadline passes while the dispatch is held.
                Arc::get_mut(&mut timing).unwrap().capture_wait = Some(Duration::from_millis(1));
            }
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
            let (mut rx, task_id) = held_capture_call(
                &executor,
                &root,
                json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":10000}),
                timing.clone(),
                cancel.clone(),
            )
            .await;
            wait_for_task_state(&ctx, "Accepted, then refused", |registry| {
                registry.runon_inputs_captured(&task_id, "deadline-session") == Some(true)
                    && registry
                        .observed_status(&task_id, "deadline-session", 0)
                        .is_some_and(|snapshot| snapshot.remote_refusal.is_some())
            })
            .await;
            if drain_ends_wait {
                cancel.drain.begin(Instant::now() + Duration::from_secs(60));
            }
            BashTimingForTest::release(&timing.result);
            let done = tokio::time::timeout(Duration::from_secs(60), rx.recv())
                .await
                .expect("the released launch must answer")
                .unwrap();
            let response = done.response_for_test();
            let text = done.text_for_test().unwrap();
            assert!(!response.success, "{case}: {response:?}");
            assert_eq!(
                response.data["code"], "remote_unavailable",
                "{case}: {response:?}"
            );
            assert!(
                response.data["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("command was not run")),
                "{case}: {response:?}"
            );
            assert_eq!(response.data["task_id"], task_id, "{case}: {response:?}");
            assert_ne!(response.data["status"], "running", "{case}: {response:?}");
            assert!(
                !text.contains(REMOTE_INPUT_CAPTURE_WARNING),
                "{case}: {text}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_replies_before_client_deadline() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, _ctx) = capture_fixture(Script::GatedAcceptance).await;
        let started = Instant::now();
        let budget =
            crate::blocking_wait::ReplyBudget::new(started, Some(started + Duration::from_secs(2)));
        let mut rx = with_bash_timing_for_test(Some(BashTimingForTest::new(started)), || {
            deadline_test_call_owned(
                &executor,
                &root,
                remote_runon_stub,
                json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":600_000}),
                budget,
                false,
            )
        });
        // The launch reply does not depend on the runner receiving exec.run.
        // Measure its real client budget without first waiting for that event.
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .unwrap()
            .unwrap();
        daemon.acceptance_gate().notify_one();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert!(response.data["task_id"].is_string(), "{response:?}");
        assert!(done
            .text_for_test()
            .unwrap()
            .contains(REMOTE_INPUT_CAPTURE_WARNING));
        assert!(
            started.elapsed() < Duration::from_millis(1700),
            "capture exceeded reply safety cutoff: {:?}",
            started.elapsed()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runon_capture_deadline_shares_timeout_and_warns_with_task_id() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) = capture_fixture(Script::GatedAcceptance).await;
        let started = Instant::now();
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "timeout":500}),
        );
        daemon.wait_for_requests("exec.run", 1).await;
        let done = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(500));
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "capture must share the call timeout, not add 60 seconds"
        );
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        let task = response.data["task_id"].as_str().unwrap();
        assert!(response.data["output"].as_str().unwrap().ends_with(
            "The runner hasn't confirmed the inputs were copied yet. Do not change or delete input files until bash_status shows the job queued or running."), "{response:?}");
        assert!(ctx
            .bash_background()
            .remote_progress(task, "deadline-session")
            .unwrap()
            .job_id
            .is_none());
        daemon.acceptance_gate().notify_one();
    }

    #[tokio::test]
    async fn local_background_reply_does_not_wait_for_remote_capture() {
        let (_dir, root) = super::super::test_support::test_root("local-no-capture-wait");
        let ctx = super::super::test_support::test_ctx();
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let mut rx = deadline_test_call(
            &executor,
            &root,
            running_bash_stub,
            json!({"command":"sleep 120", "background":true, "timeout":120000}),
        );
        // The bound only has to separate "replied at launch" from "waited for
        // the command" (120 s); a tight bound failed on a loaded Windows runner.
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("a local background launch must not wait for capture or command completion")
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert!(!done.text_for_test().unwrap().contains("hasn't confirmed"));
        let task = response.data["task_id"].as_str().unwrap();
        assert!(!ctx
            .bash_background()
            .observed_status(task, "deadline-session", 0)
            .unwrap()
            .info
            .status
            .is_terminal());
        let _ = ctx.bash_background().kill(task, "deadline-session");
    }

    #[tokio::test]
    async fn bash_deadline_refuses_contended_admission_lock() {
        let (_dir, root) = super::super::test_support::test_root("bash-admission-lock");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), super::super::test_support::test_ctx());
        let holder_executor = executor.clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        // The watchdog only breaks a deadlock if request handling tries to
        // take the lock. A correct reply arrives before the holder is released.
        let watchdog = Duration::from_secs(30);
        let holder = std::thread::spawn(move || {
            holder_executor.hold_state_lock_for_test(|| {
                held_tx.send(()).unwrap();
                released
                    .recv_timeout(watchdog)
                    .expect("release admission lock");
            })
        });
        held_rx.recv_timeout(watchdog).expect("hold admission lock");
        let mut rx = deadline_test_call(
            &executor,
            &root,
            running_bash_stub,
            json!({"command":"sleep 3"}),
        );
        let done = tokio::time::timeout(watchdog, rx.recv())
            .await
            .expect("admission must reply while the scheduler state is held")
            .unwrap();
        release.send(()).expect("the lock holder must not time out");
        holder.join().unwrap();
        assert_eq!(done.response_for_test().data["code"], "executor_busy");
    }

    async fn deadline_queue_case(saturation: bool) {
        let (_dir, root) = super::super::test_support::test_root("bash-deadline");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = 80;
            config.project_root = Some(root.as_path().into());
        });
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 1,
            read_cap: 1,
            actor_cap: 1,
            heavy_permits: 1,
            drr_quantum: 1,
        }));
        executor.register_actor(root.clone(), ctx);
        let mut holders = Vec::new();
        // Use the effective pool size: the executor clamps a requested one-
        // worker pool to two. Bind-only reserve workers cannot run bash jobs.
        for index in 0..if saturation { executor.pool_size() } else { 1 } {
            let holder_root = if saturation {
                let path = root.as_path().join(format!("other-{index}"));
                std::fs::create_dir(&path).unwrap();
                let other = ProjectRootId::from_path(path).unwrap();
                executor.register_actor(other.clone(), super::super::test_support::test_ctx());
                other
            } else {
                root.clone()
            };
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let holder = executor.submit_async(
                holder_root,
                Lane::Mutating,
                "long-writer".into(),
                Box::new(move |_| {
                    started_tx.send(()).unwrap();
                    let _ = release_rx.recv_timeout(Duration::from_secs(30));
                    Response::success("long-writer", json!({}))
                }),
            );
            started_rx.recv_timeout(Duration::from_secs(30)).unwrap();
            holders.push((release_tx, holder));
        }
        let mut rx = deadline_test_call(
            &executor,
            &root,
            running_bash_stub,
            json!({"command":"printf ran > late-command", "timeout":60000}),
        );
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await;
        for (release_tx, holder) in holders {
            release_tx.send(()).unwrap();
            holder.await.unwrap();
        }
        let response = done
            .expect("bash must refuse before the transport deadline")
            .unwrap();
        assert_eq!(
            response.response_for_test().data["code"],
            "bash_start_deadline"
        );
        let message = response.response_for_test().data["message"]
            .as_str()
            .unwrap();
        assert!(
            message.contains(if saturation {
                "workers saturated"
            } else {
                "root Mutating job long-writer"
            }),
            "{message}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !root.as_path().join("late-command").exists(),
            "a refused bash must never start later"
        );
    }

    #[tokio::test]
    async fn bash_deadline_refuses_behind_long_root_writer() {
        deadline_queue_case(false).await;
    }

    #[test]
    fn bash_deadline_distinguishes_own_admission_from_same_id_blocker() {
        let (_dir, root) = super::super::test_support::test_root("bash-admission-identity");
        let executor = Executor::new();
        executor.register_actor(root.clone(), super::super::test_support::test_ctx());
        let current = JobCancellation::new();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let done = executor.submit_tool_call_with_cancellation_async(
            root.clone(),
            Lane::Mutating,
            "reused-call".into(),
            "bash",
            Box::new(move |_| {
                entered_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(10));
                Response::success("reused-call", json!({}))
            }),
            current.clone(),
        );
        entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();

        // Model the scheduler/callback gap with admitted=false while keeping
        // the occupant stable, without relying on operating-system scheduling.
        // The job snapshot is a non-blocking read; while the scheduler holds
        // its lock the refusal falls back to the generic sentence, by design.
        // Retry until a read gets through, so the assertions below compare the
        // own-job and other-job answers rather than lock timing.
        let ((own, other), lines) = crate::logging::capture_log_lines(|| {
            let refusal = |token: &JobCancellation| {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                loop {
                    let response = startup_deadline_response(
                        "waiting-call",
                        &crate::bash_background::StartupOutcome::Refused,
                        80,
                        None,
                        false,
                        false,
                        false,
                        &executor,
                        &root,
                        token,
                        false,
                        crate::bash_background::BashStartupStep::Admission,
                    );
                    if response.data.get("detail").is_some()
                        || std::time::Instant::now() >= deadline
                    {
                        return response;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            };
            (refusal(&current), refusal(&JobCancellation::new()))
        });
        release_tx.send(()).unwrap();
        assert!(done.blocking_recv().unwrap().success);

        assert_eq!(
            own.data["message"],
            "bash startup deadline: queued for executor admission or scheduler lock; slow startup step: executor admission; command was not started"
        );
        assert!(!own.data["message"]
            .as_str()
            .unwrap()
            .contains("queued behind root Mutating job"));
        assert_eq!(
            other.data["message"],
            "bash startup deadline: queued behind root Mutating job reused-call (bash); slow startup step: executor admission; command was not started"
        );
        assert_eq!(own.data["detail"]["job_id"], other.data["detail"]["job_id"]);
        let warnings = lines
            .iter()
            .filter(|line| line.starts_with("WARN ") && line.contains("bash startup admission:"))
            .collect::<Vec<_>>();
        assert_eq!(warnings.len(), 2, "{lines:?}");
        for (response, own_job) in [(&own, true), (&other, false)] {
            assert!(!response.success);
            assert_eq!(response.data["code"], "bash_start_deadline");
            let detail = &response.data["detail"];
            assert!(detail["job_id"].as_u64().is_some_and(|id| id > 0));
            assert!(detail["age_ms"].as_u64().is_some());
            assert_eq!(detail["execution_started"], true);
            assert_eq!(detail["own_job"], own_job);
            let expected = format!(
                "job_id={} age_ms={} execution_started=true own_job={own_job}",
                detail["job_id"], detail["age_ms"],
            );
            assert_eq!(
                warnings
                    .iter()
                    .filter(|line| line.contains(&expected))
                    .count(),
                1,
                "{lines:?}"
            );
        }
    }

    #[tokio::test]
    async fn bash_deadline_refuses_executor_saturation() {
        deadline_queue_case(true).await;
    }

    fn slow_start_stub(req: RawRequest, ctx: &AppContext) -> Response {
        std::thread::sleep(Duration::from_millis(300));
        running_bash_stub(req, ctx)
    }

    fn held_before_spawn_stub(req: RawRequest, ctx: &AppContext) -> Response {
        aft_engine::test_bridge::bash_remote::enter_bash_startup_step(
            crate::bash_background::BashStartupStep::Profile,
        );
        hold_startup_checkpoint();
        running_bash_stub(req, ctx)
    }

    fn disk_full_stub(req: RawRequest, ctx: &AppContext) -> Response {
        use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};
        with_task_io_fault(TaskIoFault::LayoutEnospc, || running_bash_stub(req, ctx))
    }

    fn running_disk_full_stub(req: RawRequest, ctx: &AppContext) -> Response {
        use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};
        with_task_io_fault(TaskIoFault::RunningHook(held_running_enospc), || {
            running_bash_stub(req, ctx)
        })
    }

    fn slow_running_write_stub(req: RawRequest, ctx: &AppContext) -> Response {
        use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};
        with_task_io_fault(TaskIoFault::RunningHook(held_running_write), || {
            running_bash_stub(req, ctx)
        })
    }

    async fn startup_case(
        dispatch: DispatchFn,
        window: u64,
    ) -> (ControlledStartup, BashDeferredCompletion) {
        let mut startup = ControlledStartup::new(
            dispatch,
            window,
            "printf ran > started-command",
            Instant::now(),
            false,
            false,
        );
        let done = startup.reply_at_checkpoint().await;
        (startup, done)
    }

    #[tokio::test]
    async fn bash_deadline_fences_slow_startup_before_process_creation() {
        let (mut startup, done) = startup_case(held_before_spawn_stub, 80).await;
        assert_eq!(done.response_for_test().data["code"], "bash_start_deadline");
        startup.finish().await;
        assert!(
            !startup.call.dir.path().join("started-command").exists(),
            "a startup refusal must fence late process creation"
        );
    }

    #[cfg(unix)]
    #[test]
    fn bash_deadline_warning_and_refusal_name_the_running_startup_step() {
        let (message, lines) = crate::logging::capture_log_lines(|| {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("current-thread test runtime");
            runtime.block_on(async {
                // The test fires the deadline once the stub holds the sandbox
                // profile step. The window is only a backstop and must outlast
                // executor admission: at 80 ms a loaded macOS runner was still
                // admitting, so the backstop fired first and named admission.
                let (mut startup, done) = startup_case(held_before_spawn_stub, 3_000).await;
                let response = done.response_for_test();
                assert_eq!(response.data["code"], "bash_start_deadline");
                let message = response.data["message"]
                    .as_str()
                    .expect("startup refusal message")
                    .to_string();
                startup.finish().await;
                assert!(
                    !startup.call.dir.path().join("started-command").exists(),
                    "a refused startup must not start after the delayed step finishes"
                );
                message
            })
        });

        assert!(message.contains("sandbox profile build"), "{message}");
        let warning = lines
            .iter()
            .find(|line| line.contains("bash startup reply deadline"))
            .expect("startup deadline warning was captured");
        assert!(warning.starts_with("WARN "), "{warning}");
        assert!(warning.contains("steps="), "{warning}");
        assert!(
            warning.contains("profile:") && warning.contains("(running)"),
            "{warning}"
        );
    }

    #[tokio::test]
    async fn bash_deadline_names_enospc_during_task_directory_creation() {
        let (mut startup, done) = startup_case(disk_full_stub, 1500).await;
        let response = done.response_for_test();
        assert!(!response.success);
        assert!(
            response.data["message"]
                .as_str()
                .unwrap()
                .contains("No space left on device"),
            "{response:?}"
        );
        startup.finish().await;
        assert!(!startup.call.dir.path().join("started-command").exists());
    }

    #[tokio::test]
    async fn bash_deadline_retains_task_when_running_metadata_hits_enospc() {
        let (mut startup, done) = startup_case(running_disk_full_stub, 1000).await;
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"].as_str().expect("live task id");
        startup.finish().await;
        assert!(
            startup
                .call
                .ctx
                .bash_background()
                .test_task(task_id)
                .is_some(),
            "running process must be registered despite ENOSPC"
        );
    }

    #[tokio::test]
    async fn bash_deadline_hands_off_before_running_metadata_write_settles() {
        let (mut startup, done) = startup_case(slow_running_write_stub, 1000).await;
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"]
            .as_str()
            .expect("committed task id");
        startup.finish().await;
        assert!(
            startup
                .call
                .ctx
                .bash_background()
                .test_task(task_id)
                .is_some(),
            "receipt must name the actual late-registered task"
        );
    }

    // --- Startup reply deadline: every reply says definitely whether the
    // command runs. Process creation commits through the call's spawn
    // receipt after the starting record and control/output files exist; the
    // deadline settles the same receipt under its lock. ---

    #[cfg(unix)]
    const DEADLINE_SESSION: &str = "deadline-session";

    // Only the Unix tests below read `dir` and `ctx`; the in-process rewrite
    // test that also runs on Windows needs just the reply channel.
    #[cfg_attr(not(unix), allow(dead_code))]
    struct StartupCall {
        dir: tempfile::TempDir,
        ctx: Arc<AppContext>,
        rx: mpsc::Receiver<BashDeferredCompletion>,
    }

    // Freeze receipt time and stop dispatch at a named write/commit boundary.
    // The timer cannot win admission just because a shell or the executor is slow.
    struct ControlledStartup {
        call: StartupCall,
        timing: Arc<BashTimingForTest>,
    }

    impl ControlledStartup {
        fn new(
            dispatch: DispatchFn,
            window: u64,
            command: &str,
            received_at: Instant,
            server_completion: bool,
            rewrite: bool,
        ) -> Self {
            let mut timing = BashTimingForTest::new(received_at);
            Arc::get_mut(&mut timing).unwrap().dispatch = Some(dispatch);
            let call = with_bash_timing_for_test(Some(timing.clone()), || {
                startup_call(
                    controlled_startup_dispatch,
                    window,
                    command,
                    received_at,
                    server_completion,
                    rewrite,
                )
            });
            Self { call, timing }
        }

        async fn reply_at_checkpoint(&mut self) -> BashDeferredCompletion {
            tokio::time::timeout(Duration::from_secs(20), async {
                tokio::select! {
                    _ = self.timing.checkpoint.notified() => {
                        self.timing.startup.armed.notified().await;
                        self.timing.startup.fire.notify_one();
                    }
                    // A layout failure or prompt rewrite has no held write.
                    _ = self.timing.finished.notified() => {}
                }
                self.call.rx.recv().await.expect("startup reply")
            })
            .await
            .expect("startup checkpoint/reply hang guard")
        }

        async fn finish(&mut self) {
            BashTimingForTest::release(&self.timing.result);
            // Channel closure joins the late dispatch and reply path. An empty
            // quiet window would not prove that a refused job cannot run later.
            let extra = tokio::time::timeout(Duration::from_secs(20), self.call.rx.recv())
                .await
                .expect("late startup dispatch hang guard");
            assert!(extra.is_none(), "only one terminal reply");
        }
    }

    impl Drop for ControlledStartup {
        fn drop(&mut self) {
            BashTimingForTest::release(&self.timing.result);
        }
    }

    fn controlled_startup_dispatch(req: RawRequest, ctx: &AppContext) -> Response {
        let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
        let response = timing.dispatch.unwrap()(req, ctx);
        timing.finished.notify_one();
        response
    }

    fn hold_startup_checkpoint() {
        let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
        timing.checkpoint.notify_one();
        let _released = timing
            .result
            .1
            .wait_while(timing.result.0.lock().unwrap(), |released| !*released)
            .unwrap();
    }

    fn held_running_write() -> std::io::Result<()> {
        hold_startup_checkpoint();
        Ok(())
    }

    fn held_running_enospc() -> std::io::Result<()> {
        hold_startup_checkpoint();
        Err(std::io::Error::new(
            std::io::ErrorKind::StorageFull,
            "No space left on device",
        ))
    }

    #[cfg(unix)]
    fn held_starting_record_stub(req: RawRequest, ctx: &AppContext) -> Response {
        use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};
        with_task_io_fault(TaskIoFault::StartingHook(hold_startup_checkpoint), || {
            running_bash_stub(req, ctx)
        })
    }

    #[cfg(unix)]
    async fn approved_startup_call(client_window: Duration) -> StartupCall {
        let (dir, root) = super::super::test_support::test_root("bash-approved-startup");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(root.as_path().into());
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let route = route_key(1, 1);
        // A first-party spawn principal isolates startup timing from the native
        // sandbox helper executable, which is not built by lib-only tests.
        let identity = super::super::test_support::route_identity(&root, DEADLINE_SESSION);
        // Backdate receipt instead of sleeping through the permission prompt.
        let received_at = Instant::now() - Duration::from_secs(25);
        let reply_budget =
            crate::blocking_wait::ReplyBudget::new(received_at, Some(received_at + client_window));
        let prompt_deadline = received_at + Duration::from_secs(60);
        assert!(Instant::now() < prompt_deadline);
        let mut pending = HashMap::from([(
            ReverseCorrKey { route, corr: 2 },
            PendingBashAsk {
                handles_progress: false,
                route,
                tool_corr: 1,
                tool_flags: control_flags(),
                tool_ver: PROTOCOL_VERSION,
                root: root.clone(),
                project_root: root.as_path().into(),
                session_id: identity.session.clone(),
                spawn_principal: identity.spawn_principal.clone(),
                edit_slot_survives: None,
                call_key: None,
                request_id: "approved-startup".into(),
                arguments: json!({
                    "command": "printf ran > started-command; printf approval-complete",
                    "timeout": 5000,
                    "wait": true,
                }),
                format_context: crate::subc_format::FormatContext::default(),
                cancel: BashWaitCancel {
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
                grants: Vec::new(),
                repeat: None,
                worker_session: false,
                worker_preset: false,
                reply_budget,
                asked_at: received_at,
                expires_at: reply_budget.cap(prompt_deadline),
            },
        )]);
        let approval = Frame::build_with_version(
            PROTOCOL_VERSION,
            FrameType::Response,
            control_flags(),
            route.channel,
            route.epoch,
            2,
            serde_json::to_vec(&json!({"decision": "allow"})).unwrap(),
        )
        .unwrap();
        let (writer_tx, _writer_rx) = mpsc::channel(8);
        let (completion_tx, rx) = mpsc::channel(8);
        let (touch_tx, _) = mpsc::channel(8);
        handle_bash_elicitation_reply(
            &writer_tx,
            &approval,
            false,
            &mut pending,
            &HashMap::from([(route, identity)]),
            &mut HashMap::new(),
            &executor,
            &Arc::new(Notify::new()),
            &completion_tx,
            &touch_tx,
            &Arc::new(DispatchPathMetrics::new()),
            &mut HashMap::new(),
            running_bash_stub,
        )
        .await
        .unwrap();
        assert!(pending.is_empty(), "approval must consume the pending ask");
        StartupCall { dir, ctx, rx }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn permission_approval_after_25_seconds_starts_within_60_second_prompt_limit() {
        let mut call = approved_startup_call(Duration::from_secs(180)).await;
        let done = first_reply(&mut call, Duration::from_secs(10)).await;
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "completed", "{response:?}");
        assert!(response.data["output"]
            .as_str()
            .unwrap()
            .contains("approval-complete"));
        assert!(call.dir.path().join("started-command").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn permission_approval_without_reply_budget_refuses_startup() {
        // A 48 s client window reserves half for reply delivery, leaving no
        // startup time when approval arrives at 25 s, even before prompt expiry.
        let mut call = approved_startup_call(Duration::from_secs(48)).await;
        let done = first_reply(&mut call, Duration::from_secs(10)).await;
        assert_not_started_refusal(done.response_for_test());
        assert_never_started(&call);
    }

    fn startup_call(
        dispatch: DispatchFn,
        window: u64,
        command: &str,
        received_at: Instant,
        server_completion: bool,
        rewrite: bool,
    ) -> StartupCall {
        let (dir, root) = super::super::test_support::test_root("bash-startup-outcome");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = window;
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(dir.path().join("storage"));
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.experimental_bash_rewrite = rewrite;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let rx = deadline_test_call_owned(
            &executor,
            &root,
            dispatch,
            json!({"command": command, "timeout": 60000}),
            received_at,
            server_completion,
        );
        StartupCall { dir, ctx, rx }
    }

    async fn first_reply(call: &mut StartupCall, within: Duration) -> BashDeferredCompletion {
        tokio::time::timeout(within, call.rx.recv())
            .await
            .expect("bash must answer within its reply budget")
            .expect("bash completion channel open")
    }

    /// Task ids that have a record in the session's task store, on disk.
    #[cfg(unix)]
    fn task_records_on_disk(ctx: &AppContext) -> Vec<String> {
        let session_dir = crate::bash_background::persistence::session_tasks_dir(
            &crate::bash_background::task_storage_dir(ctx),
            DEADLINE_SESSION,
        );
        match crate::bash_background::persistence::discover_task_ids(&session_dir) {
            Ok((ids, _)) => ids,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(error) => panic!("cannot list task records: {error}"),
        }
    }

    /// Asserts the call's command never ran and never will: no process side
    /// effect, no registered task, no task record on disk.
    #[cfg(unix)]
    fn assert_never_started(call: &StartupCall) {
        assert!(
            !call.dir.path().join("started-command").exists(),
            "a startup reported as not started must never run"
        );
        assert!(
            call.ctx.bash_background().list(0).is_empty(),
            "a refused startup must not register a task"
        );
        assert_eq!(
            task_records_on_disk(&call.ctx),
            Vec::<String>::new(),
            "a refused startup must not leave a task record"
        );
    }

    #[cfg(unix)]
    fn assert_not_started_refusal(response: &Response) {
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "bash_start_deadline", "{response:?}");
        let message = response.data["message"].as_str().unwrap();
        assert!(
            message.contains("command was not started"),
            "a refusal must say definitely that the command did not start: {message}"
        );
    }

    #[cfg(unix)]
    async fn wait_for_terminal(ctx: &AppContext, task_id: &str) -> crate::protocol::BgTaskStatus {
        let give_up = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(snapshot) =
                ctx.bash_background()
                    .observed_status(task_id, DEADLINE_SESSION, 0)
            {
                if snapshot.info.status.is_terminal() {
                    return snapshot.info.status;
                }
            }
            assert!(Instant::now() < give_up, "task {task_id} never finished");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[cfg(unix)]
    fn slow_starting_record_stub(req: RawRequest, ctx: &AppContext) -> Response {
        use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};
        with_task_io_fault(
            TaskIoFault::StartingDelay(Duration::from_millis(300)),
            || running_bash_stub(req, ctx),
        )
    }

    #[cfg(unix)]
    fn slow_running_record_stub(req: RawRequest, ctx: &AppContext) -> Response {
        use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};
        with_task_io_fault(
            TaskIoFault::RunningDelay(Duration::from_millis(1200)),
            || running_bash_stub(req, ctx),
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocking_bash_startup_ignores_the_foreground_window() {
        for (blocking_flag, value, nested) in [
            ("wait", json!(true), false),
            ("block_to_completion", json!(true), false),
            ("wait", json!("true"), true),
            ("block_to_completion", json!(1), false),
        ] {
            let (_dir, root) = super::super::test_support::test_root("blocking-startup");
            let ctx = super::super::test_support::test_ctx();
            ctx.update_config(|config| {
                config.foreground_wait_window_ms = 500;
                config.project_root = Some(root.as_path().into());
                config.sandbox.profile.head = crate::config::SandboxMode::Off;
            });
            let executor = Arc::new(Executor::new());
            executor.register_actor(root.clone(), ctx);
            let mut arguments = json!({"command": "printf startup-terminal", "timeout": 5000});
            arguments[blocking_flag] = value;
            if nested {
                arguments = json!({"params": arguments});
            }
            let mut replies =
                deadline_test_call(&executor, &root, slow_running_record_stub, arguments);
            let done = tokio::time::timeout(Duration::from_secs(5), replies.recv())
                .await
                .unwrap()
                .unwrap();
            let response = done.response_for_test();
            assert!(response.success, "{blocking_flag}: {response:?}");
            assert_eq!(
                response.data["status"], "completed",
                "{blocking_flag}: {response:?}"
            );
            assert!(response.data["output"]
                .as_str()
                .unwrap()
                .contains("startup-terminal"));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocking_bash_startup_ignores_the_foreground_window_before_commit() {
        let (_dir, root) = super::super::test_support::test_root("blocking-precommit-startup");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = 100;
            config.project_root = Some(root.as_path().into());
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let mut replies = deadline_test_call(
            &executor,
            &root,
            slow_starting_record_stub,
            json!({"command": "printf startup-terminal", "wait": true, "timeout": 5000}),
        );
        let done = tokio::time::timeout(Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "completed", "{response:?}");
        assert!(response.data["output"]
            .as_str()
            .unwrap()
            .contains("startup-terminal"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocking_bash_startup_still_obeys_the_wait_cap() {
        let (_dir, root) = super::super::test_support::test_root("blocking-startup-cap");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = 100;
            config.bash.worker_wait_max_ms = 500;
            config.project_root = Some(root.as_path().into());
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let mut replies = deadline_test_call(
            &executor,
            &root,
            slow_running_record_stub,
            json!({"command": "sleep 2", "wait": true, "timeout": 5000}),
        );
        let done = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "running", "{response:?}");
        let output = response.data["output"].as_str().unwrap();
        assert!(output.contains("0.5s"), "{response:?}");
        assert!(output.contains("wait limit"), "{response:?}");
        assert!(
            !output.contains("Foreground bash didn't finish"),
            "{response:?}"
        );
        let task_id = response.data["task_id"].as_str().unwrap();
        assert_eq!(
            wait_for_terminal(&ctx, task_id).await,
            crate::protocol::BgTaskStatus::Completed
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocking_committed_startup_waits_past_the_admission_budget() {
        let (_dir, root) = super::super::test_support::test_root("blocking-committed-startup");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = 100;
            config.bash.worker_wait_max_ms = 20_000;
            config.project_root = Some(root.as_path().into());
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        // Leave 500 ms to commit; the running-record delay crosses the separate
        // 15 s admission deadline while the blocking cap still has time left.
        let mut replies = deadline_test_call_received(
            &executor,
            &root,
            slow_running_record_stub,
            json!({"command": "printf committed-terminal", "wait": true, "timeout": 5000}),
            Instant::now() - Duration::from_millis(14_500),
        );
        let done = tokio::time::timeout(Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "completed", "{response:?}");
        assert!(response.data["output"]
            .as_str()
            .unwrap()
            .contains("committed-terminal"));
    }

    #[cfg(unix)]
    fn terminal_bash_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let mut response = running_bash_stub(req, ctx);
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"].as_str().unwrap().to_string();
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let snapshot = ctx
                .bash_background()
                .observed_status(&task_id, DEADLINE_SESSION, 0)
                .unwrap();
            if snapshot.info.status.is_terminal() {
                // Deliver a terminal launch observation deterministically, rather
                // than racing the child against spawn-response construction.
                response.data["status"] = serde_json::to_value(snapshot.info.status).unwrap();
                return response;
            }
            assert!(Instant::now() < deadline, "task {task_id} did not finish");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_spawn_observation_keeps_foreground_output() {
        let (_dir, root) = super::super::test_support::test_root("terminal-spawn-output");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(root.as_path().into());
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let mut replies = deadline_test_call(
            &executor,
            &root,
            terminal_bash_stub,
            json!({"command": "printf terminal-spawn-output", "wait": true}),
        );
        let done = tokio::time::timeout(Duration::from_secs(5), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "completed", "{response:?}");
        assert!(response.data["output"]
            .as_str()
            .expect("foreground reply includes output")
            .contains("terminal-spawn-output"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn blocking_bash_still_fences_expired_startup_admission() {
        let (dir, root) = super::super::test_support::test_root("blocking-expired-startup");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = 100;
            config.bash.worker_wait_max_ms = 20_000;
            config.project_root = Some(root.as_path().into());
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let mut replies = deadline_test_call_received(
            &executor,
            &root,
            running_bash_stub,
            json!({"command": "printf ran > started-command", "wait": true, "timeout": 5000}),
            Instant::now() - Duration::from_millis(15_100),
        );
        let done = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        assert_not_started_refusal(done.response_for_test());
        assert!(!dir.path().join("started-command").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_deadline_during_control_file_write_says_not_started_and_never_starts() {
        let mut startup = ControlledStartup::new(
            held_starting_record_stub,
            80,
            "printf ran > started-command",
            Instant::now(),
            false,
            false,
        );
        let done = startup.reply_at_checkpoint().await;
        let response = done.response_for_test();
        assert_not_started_refusal(&response);
        assert!(
            response.data["message"]
                .as_str()
                .unwrap()
                .contains("before process creation committed"),
            "{response:?}"
        );
        startup.finish().await;
        assert_never_started(&startup.call);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_deadline_after_commit_hands_off_the_task_and_it_completes() {
        let mut startup = ControlledStartup::new(
            slow_running_write_stub,
            500,
            "printf ran > started-command",
            Instant::now(),
            false,
            false,
        );
        let done = startup.reply_at_checkpoint().await;
        let response = done.response_for_test();
        assert!(
            response.success,
            "a committed startup must be handed off: {response:?}"
        );
        assert_eq!(response.data["status"], "running");
        let task_id = response.data["task_id"]
            .as_str()
            .expect("handoff names the task")
            .to_string();
        assert!(
            response.data["output"].as_str().unwrap().contains(&task_id),
            "{response:?}"
        );
        startup.finish().await;
        assert_eq!(
            wait_for_terminal(&startup.call.ctx, &task_id).await,
            crate::protocol::BgTaskStatus::Completed
        );
        assert!(startup.call.dir.path().join("started-command").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_deadline_at_the_commit_boundary_is_never_ambiguous() {
        use crate::bash_background::{with_spawn_receipt, SpawnReceipt};
        use aft_engine::test_bridge::bash_remote::with_spawn_commit_time_for_test;

        // Drive the real spawn path at exact clock positions, then settle its
        // receipt as the subc reply timer does. A delay sweep can miss the
        // commit-side refusal entirely when the timer wins every late case.
        for offset in [-1i32, 0, 1] {
            let (dir, root) = super::super::test_support::test_root("bash-commit-boundary");
            let ctx = super::super::test_support::test_ctx();
            ctx.update_config(|config| {
                config.project_root = Some(root.as_path().into());
                config.storage_dir = Some(dir.path().join("storage"));
                config.sandbox.profile.head = crate::config::SandboxMode::Off;
            });
            let (_tx, rx) = mpsc::channel(1);
            let call = StartupCall { dir, ctx, rx };
            let deadline = Instant::now();
            let now = match offset {
                -1 => deadline - Duration::from_nanos(1),
                0 => deadline,
                _ => deadline + Duration::from_nanos(1),
            };
            let receipt = Arc::new(SpawnReceipt::new(deadline));
            let response = with_spawn_receipt(receipt.clone(), || {
                with_spawn_commit_time_for_test(now, || {
                    running_bash_stub(
                        RawRequest {
                            id: "deadline-call".into(),
                            command: "bash".into(),
                            lsp_hints: None,
                            session_id: Some("deadline-session".into()),
                            params: json!({"command": "printf ran > started-command", "timeout": 60000}),
                        },
                        &call.ctx,
                    )
                })
            });
            assert_eq!(
                response.success,
                offset < 0,
                "offset {offset}: {response:?}"
            );
            let deadline_response = startup_deadline_response(
                "deadline-call",
                &receipt.expire(),
                200,
                None,
                false,
                false,
                false,
                &Executor::new(),
                &root,
                &JobCancellation::new(),
                true,
                receipt.startup_step_snapshot().current(),
            );
            assert_eq!(deadline_response.success, response.success);
            if offset < 0 {
                let task_id = response.data["task_id"]
                    .as_str()
                    .expect("commit before deadline must return a task id")
                    .to_string();
                assert_eq!(deadline_response.data["task_id"], task_id);
                assert_eq!(
                    wait_for_terminal(&call.ctx, &task_id).await,
                    crate::protocol::BgTaskStatus::Completed,
                    "offset {offset}"
                );
                assert!(
                    call.dir.path().join("started-command").exists(),
                    "handed-off task must have run"
                );
            } else {
                assert_not_started_refusal(&response);
                assert_not_started_refusal(&deadline_response);
                assert_never_started(&call);
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn server_owned_bash_committed_at_deadline_is_outcome_unknown_with_task_id() {
        let mut startup = ControlledStartup::new(
            slow_running_write_stub,
            500,
            "printf ran > started-command",
            Instant::now() - Duration::from_millis(19_500),
            true,
            false,
        );
        let done = startup.reply_at_checkpoint().await;
        let response = done.response_for_test();
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "outcome_unknown_startup_deadline");
        let task_id = response.data["task_id"]
            .as_str()
            .expect("outcome-unknown names the started task");
        let message = response.data["message"].as_str().unwrap();
        assert!(
            message.contains(&format!("bash_status {task_id}")),
            "{message}"
        );
        assert!(!message.contains("not started"), "{message}");
        startup.finish().await;
    }

    #[cfg(unix)]
    fn slow_rewrite_stub(req: RawRequest, ctx: &AppContext) -> Response {
        hold_startup_checkpoint();
        crate::bash_rewrite::try_rewrite_for_request(
            "echo fenced >> notes.txt",
            &req.id,
            req.session_id.as_deref(),
            &req.host_tool_names(),
            ctx,
            &crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        )
        .expect("the append rewrite accepts this command")
    }

    #[cfg(unix)]
    fn prompt_rewrite_stub(req: RawRequest, ctx: &AppContext) -> Response {
        crate::bash_rewrite::try_rewrite_for_request(
            "echo fenced >> notes.txt",
            &req.id,
            req.session_id.as_deref(),
            &req.host_tool_names(),
            ctx,
            &crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
        )
        .expect("the append rewrite accepts this command")
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn in_process_rewrite_is_fenced_like_process_creation() {
        // Control: inside the budget the rewrite runs and appends.
        let mut startup = ControlledStartup::new(
            prompt_rewrite_stub,
            2000,
            "unused",
            Instant::now(),
            false,
            true,
        );
        let done = startup.reply_at_checkpoint().await;
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        startup.finish().await;
        assert!(startup.call.dir.path().join("notes.txt").exists());

        // Past the budget the rewrite must not run once the caller was told
        // the command was not started.
        let mut startup =
            ControlledStartup::new(slow_rewrite_stub, 80, "unused", Instant::now(), false, true);
        let done = startup.reply_at_checkpoint().await;
        let response = done.response_for_test();
        assert_not_started_refusal(&response);
        startup.finish().await;
        assert!(
            !startup.call.dir.path().join("notes.txt").exists(),
            "a refused rewrite must never append"
        );
    }

    impl BashTimingForTest {
        fn release(gate: &(std::sync::Mutex<bool>, std::sync::Condvar)) {
            *gate.0.lock().unwrap() = true;
            gate.1.notify_all();
        }

        fn wait(gate: &(std::sync::Mutex<bool>, std::sync::Condvar), label: &str) {
            let (open, _) = gate
                .1
                .wait_timeout_while(gate.0.lock().unwrap(), Duration::from_secs(30), |open| {
                    !*open
                })
                .unwrap();
            assert!(*open, "{label} gate was not released");
        }

        async fn event(event: &tokio::sync::Notify, label: &str) {
            tokio::time::timeout(Duration::from_secs(30), event.notified())
                .await
                .unwrap_or_else(|_| panic!("{label} event was not observed"));
        }
    }

    fn gated_inline_stub(req: RawRequest, _ctx: &AppContext) -> Response {
        let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
        BashTimingForTest::wait(&timing.admission, "inline admission");
        aft_engine::test_bridge::bash_remote::commit_spawn_receipt_inline()
            .expect("commit before injected deadline");
        timing.committed.notify_one();
        BashTimingForTest::wait(&timing.result, "inline result");
        Response::success(req.id, json!({ "output": "inline done" }))
    }

    fn gated_running_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
        BashTimingForTest::wait(&timing.admission, "task admission");
        let response = running_bash_stub(req, ctx);
        assert!(response.success, "{response:?}");
        *timing.task_id.lock().unwrap() = Some(
            response.data["task_id"]
                .as_str()
                .expect("registered task id")
                .to_string(),
        );
        timing.committed.notify_one();
        response
    }

    fn gated_native_running_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
        BashTimingForTest::wait(&timing.admission, "task admission");
        #[cfg(not(windows))]
        let response = running_bash_stub(req, ctx);
        #[cfg(windows)]
        let response = aft_engine::test_bridge::bash_remote::bash_background::spawn(
            &req.id,
            req.session(),
            "ping -n 60 127.0.0.1",
            crate::bash_background::BashShell::Powershell,
            PathBuf::from("powershell.exe"),
            None,
            None,
            crate::bash_background::HardKill::from_timeout_ms(None),
            ctx,
            false,
            false,
            false,
            false,
            24,
            80,
            Vec::new(),
            false,
            None,
            None,
        );
        assert!(response.success, "{response:?}");
        *timing.task_id.lock().unwrap() = Some(
            response.data["task_id"]
                .as_str()
                .expect("registered task id")
                .to_string(),
        );
        timing.committed.notify_one();
        response
    }

    #[tokio::test]
    async fn blocking_bash_deadline_handoff_preserves_wait_limit_guidance() {
        // Force the reply watchdog to win while the ordinary wait is blocked
        // on the executor and task lock, rather than depending on timer jitter.
        for worker_session in [true, false] {
            for mode in ["wait", "block_to_completion", "foreground"] {
                let (dir, root) = super::super::test_support::test_root("blocking-handoff");
                let ctx = super::super::test_support::test_ctx();
                ctx.update_config(|config| {
                    config.bash.worker_wait_max_ms = 1500;
                    config.foreground_wait_window_ms = 1500;
                    config.project_root = Some(root.as_path().into());
                    config.storage_dir = Some(dir.path().join("storage"));
                    config.sandbox.profile.head = crate::config::SandboxMode::Off;
                    config.sandbox.profile.worker = crate::config::SandboxMode::Off;
                });
                let executor = Arc::new(Executor::new());
                executor.register_actor(root.clone(), ctx.clone());
                let received_at = Instant::now();
                let timing = BashTimingForTest::new(received_at);
                let command = if cfg!(windows) {
                    "ping -n 60 127.0.0.1"
                } else {
                    "sleep 60"
                };
                let mut arguments = json!({"command": command, "foreground_orchestrate": true});
                if mode != "foreground" {
                    arguments[mode] = json!(true);
                }
                let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
                    deadline_test_call_controlled(
                        &executor,
                        &root,
                        gated_native_running_stub,
                        arguments,
                        received_at,
                        false,
                        worker_session,
                        Arc::new(DispatchPathMetrics::new()),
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
                    )
                });
                BashTimingForTest::event(&timing.startup.armed, "startup deadline armed").await;
                BashTimingForTest::release(&timing.admission);
                tokio::select! {
                    biased;
                    done = rx.recv() => panic!("startup answered before registration: {:?}", done.unwrap().response_for_test()),
                    _ = BashTimingForTest::event(&timing.committed, "task registered") => {},
                }
                let task_id = timing.task_id.lock().unwrap().clone().unwrap();
                let task = ctx.bash_background().test_task(&task_id).unwrap();
                BashTimingForTest::event(&timing.reply.armed, "reply watchdog armed").await;
                let (held_tx, held_rx) = oneshot::channel();
                let (release_tx, release_rx) = std::sync::mpsc::channel();
                let holder = executor.submit_async(
                    root,
                    Lane::Mutating,
                    "held-writer".into(),
                    Box::new(move |_| {
                        let _state = task.test_state().lock().unwrap();
                        held_tx.send(()).unwrap();
                        let _ = release_rx.recv_timeout(Duration::from_secs(5));
                        Response::success("held-writer", json!({}))
                    }),
                );
                held_rx.await.unwrap();
                timing.reply.fire.notify_one();
                let done = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await;
                let _ = release_tx.send(());
                holder.await.unwrap();
                let _ = ctx.bash_background().kill(&task_id, "deadline-session");
                let done = done
                    .expect("reply must bypass the held writer and task lock")
                    .unwrap();
                let result = done.result.expect("deadline handoff response");
                assert!(result.response.success, "{:?}", result.response);
                assert_eq!(result.response.data["task_id"], task_id);
                assert_eq!(result.response.data["status"], "running");
                if mode == "foreground" {
                    assert!(
                        result.text.contains("was promoted to background"),
                        "{}",
                        result.text
                    );
                    assert!(
                        !result.text.contains("worker wait limit"),
                        "{}",
                        result.text
                    );
                    continue;
                }
                assert!(
                    result.text.contains("still running after 1.5s"),
                    "worker={worker_session} {mode}: {}",
                    result.text
                );
                assert!(result.text.contains("it was not killed"), "{}", result.text);
                assert!(
                    result.text.contains("AFT kills this task at "),
                    "{}",
                    result.text
                );
                assert!(
                    result.text.contains("its default background limit"),
                    "{}",
                    result.text
                );
                assert!(
                    !result.text.contains("was promoted to background"),
                    "{}",
                    result.text
                );
            }
        }
    }

    #[tokio::test]
    async fn committed_inline_rewrite_answers_with_its_result_or_outcome_unknown() {
        for settles in [true, false] {
            // Start with the 500 ms admission budget already elapsed. Freeze
            // the receipt's commit clock at request arrival and release the
            // startup timer only after the stub reports its inline commit;
            // executor scheduling speed must not decide the startup outcome.
            let received_at = Instant::now() - Duration::from_millis(1000);
            let timing = BashTimingForTest::new(received_at);
            let mut call = with_bash_timing_for_test(Some(timing.clone()), || {
                startup_call(gated_inline_stub, 500, "unused", received_at, false, false)
            });
            BashTimingForTest::event(&timing.startup.armed, "startup deadline armed").await;
            BashTimingForTest::release(&timing.admission);
            tokio::select! {
                biased;
                done = call.rx.recv() => panic!("startup answered before inline commit: {:?}", done.unwrap().response_for_test()),
                _ = BashTimingForTest::event(&timing.committed, "inline receipt committed") => {},
            }
            timing.startup.fire.notify_one();
            BashTimingForTest::event(&timing.inline_settle.armed, "inline settle entered").await;
            if settles {
                BashTimingForTest::release(&timing.result);
            } else {
                timing.inline_settle.fire.notify_one();
            }
            let done = first_reply(&mut call, Duration::from_millis(3000)).await;
            // Release the blocked stub even if the assertions below fail.
            BashTimingForTest::release(&timing.result);
            let response = done.response_for_test();
            if settles {
                assert!(
                    response.success,
                    "a settled rewrite returns its own reply: {response:?}"
                );
                assert_eq!(response.data["output"], "inline done");
            } else {
                assert!(!response.success, "{response:?}");
                assert_eq!(response.data["code"], "outcome_unknown_startup_deadline");
            }
        }
    }

    #[tokio::test]
    async fn bash_deadline_promotion_bypasses_root_writer_and_task_lock() {
        let (dir, root) = super::super::test_support::test_root("bash-poll-deadline");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = 2000;
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(dir.path().join("storage"));
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let mut rx = deadline_test_call(
            &executor,
            &root,
            running_bash_stub,
            json!({"command":"sleep 4", "timeout":60000}),
        );
        let started_by = Instant::now() + Duration::from_secs(30);
        let task = loop {
            if let Some(snapshot) = ctx.bash_background().list(0).first() {
                break ctx
                    .bash_background()
                    .test_task(&snapshot.info.task_id)
                    .unwrap();
            }
            assert!(
                Instant::now() < started_by,
                "task startup must fit the test budget"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = executor.submit_async(
            root,
            Lane::Mutating,
            "writer-after-spawn".into(),
            Box::new(move |_| {
                let _state = task.test_state().lock().unwrap();
                held_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Response::success("writer-after-spawn", json!({}))
            }),
        );
        held_rx.recv_timeout(Duration::from_secs(30)).unwrap();
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await;
        release_tx.send(()).unwrap();
        holder.await.unwrap();
        let done = done
            .expect("promotion must bypass both executor and registry locks")
            .unwrap();
        assert!(done.response_for_test().success);
        assert!(done.response_for_test().data["task_id"].as_str().is_some());
        assert!(
            !matches!(
                tokio::time::timeout(Duration::from_millis(100), rx.recv()).await,
                Ok(Some(_))
            ),
            "only one terminal reply"
        );
    }

    #[tokio::test]
    async fn bash_deadline_handoff_observes_repeat_while_task_lock_is_held() {
        let (dir, root) = super::super::test_support::test_root("bash-repeat-deadline");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = 2000;
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(dir.path().join("storage"));
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let arguments = json!({"command":"sleep 60", "timeout":60000});
        let call = crate::response_finalize::repeat_breaker::RepeatCall::new("bash", &arguments);
        // Seed prior calls with injected times instead of spending thirty
        // seconds waiting for the breaker's minimum observation span.
        let now = Instant::now();
        for (age, output) in [(32, "first task"), (16, "second task")] {
            assert!(ctx
                .repeat_breaker()
                .observe_at(
                    "deadline-session",
                    &call,
                    crate::response_finalize::repeat_breaker::output_hash(output),
                    now - Duration::from_secs(age),
                )
                .is_none());
        }
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        // Admission is deliberately later than the foreground deadline. The
        // test fires that deadline only after registration and lock acquisition,
        // so it exercises handoff under contention rather than scheduler speed.
        let received_at = Instant::now() - Duration::from_millis(3000);
        let timing = BashTimingForTest::new(received_at);
        let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
            deadline_test_call_received(
                &executor,
                &root,
                gated_running_stub,
                arguments,
                received_at,
            )
        });
        BashTimingForTest::event(&timing.startup.armed, "task startup deadline armed").await;
        BashTimingForTest::release(&timing.admission);
        tokio::select! {
            biased;
            done = rx.recv() => panic!("startup answered before task registration: {:?}", done.unwrap().response_for_test()),
            _ = BashTimingForTest::event(&timing.committed, "task registered") => {},
        }
        let task_id = timing.task_id.lock().unwrap().clone().unwrap();
        let task = ctx.bash_background().test_task(&task_id).unwrap();
        BashTimingForTest::event(&timing.reply.armed, "foreground deadline armed").await;
        let (held_tx, held_rx) = oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let holder = executor.submit_async(
            root,
            Lane::Mutating,
            "held-writer".into(),
            Box::new(move |_| {
                let _state = task.test_state().lock().unwrap();
                held_tx.send(()).unwrap();
                let _ = release_rx.recv_timeout(Duration::from_secs(5));
                Response::success("held-writer", json!({}))
            }),
        );
        tokio::time::timeout(Duration::from_secs(30), held_rx)
            .await
            .expect("writer must acquire task lock")
            .unwrap();
        timing.reply.fire.notify_one();
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv()).await;
        release_tx.send(()).unwrap();
        holder.await.unwrap();
        let done = done
            .expect("handoff must bypass the held writer and task lock")
            .unwrap();
        let result = done.result.expect("handoff response");
        let task_id = result.response.data["task_id"]
            .as_str()
            .expect("handoff task id");
        let _ = ctx.bash_background().kill(task_id, "deadline-session");
        assert!(
            result
                .text
                .contains("This is the 3rd call with the same arguments"),
            "deadline handoff must steer: {}",
            result.text
        );
        assert!(
            !matches!(
                tokio::time::timeout(Duration::from_millis(100), rx.recv()).await,
                Ok(Some(_))
            ),
            "only one terminal reply"
        );
        let next = ctx
            .repeat_breaker()
            .observe_at("deadline-session", &call, 0, Instant::now())
            .expect("fourth call");
        assert_eq!(next.count, 4, "the deadline path observes exactly once");
    }

    impl Drop for DeferredWaitReleaseGuard {
        fn drop(&mut self) {
            for path in &self.0 {
                let _ = std::fs::write(path, b"release");
            }
        }
    }

    #[tokio::test]
    async fn cap_many_deferred_bash_waits_leave_maintenance_admission_available() {
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 6,
            read_cap: 1,
            actor_cap: 1,
            heavy_permits: 1,
            drr_quantum: 1,
        }));
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (completion_tx, mut completion_rx) = mpsc::channel(16);
        let (poll_touch_tx, mut poll_touch_rx) = mpsc::channel(16);
        let mut roots = Vec::new();

        for index in 0..5 {
            let (dir, root) = super::super::test_support::test_root(&format!("bash-wait-{index}"));
            executor.register_actor(root.clone(), super::super::test_support::test_ctx());
            roots.push((dir, root));
        }

        let releases = DeferredWaitReleaseGuard(
            roots
                .iter()
                .take(4)
                .map(|(_, root)| root.as_path().join("release"))
                .collect(),
        );
        for (index, (_, root)) in roots.iter().take(4).enumerate() {
            // Each command polls for its release file. Windows runs bash commands
            // through PowerShell, so the loop is written in its syntax there.
            #[cfg(windows)]
            let command =
                crate::test_gate::powershell_gate(&releases.0[index].display().to_string(), 10);
            #[cfg(not(windows))]
            let command =
                crate::test_gate::gate(&format!("'{}'", releases.0[index].display()), "sleep 0.01");
            let connection = PersistentCancelSignal::new();
            let route = PersistentCancelSignal::new();
            submit_deferred_bash(
                false,
                &executor,
                &completion_tx,
                &poll_touch_tx,
                &metrics,
                running_bash_stub,
                root.clone(),
                root.as_path().to_path_buf(),
                format!("session-{index}"),
                format!("wait-{index}"),
                RouteChannel {
                    channel: index as u16 + 1,
                    epoch: 1,
                },
                index as u64 + 1,
                Flags::new(false, Priority::Passive, false),
                PROTOCOL_VERSION,
                json!({
                    "command": command,
                    "wait": true,
                    "timeout": 60_000,
                }),
                crate::subc_format::FormatContext::default(),
                BashWaitCancel {
                    keepalive: None,
                    speech_seed: None,
                    run_scope: None,
                    scope: None,
                    late_results: false,
                    ledger_carrier: None,
                    connection,
                    route,
                    drain: drain::ModuleDrainWindow::default(),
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
                super::remote_policy::RemoteSource::None,
                Instant::now(),
            );
        }

        let waits_started_by = Instant::now() + Duration::from_secs(60);
        while metrics
            .deferred_bash_waits_in_flight
            .load(Ordering::Relaxed)
            < 4
        {
            assert!(
                Instant::now() < waits_started_by,
                "all deferred bash waits should park off executor workers"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }

        // Every caller keeps its tool call open until the command actually exits.
        assert!(completion_rx.try_recv().is_err());
        assert_eq!(
            executor
                .try_dispatch_liveness_snapshot()
                .expect("dispatch liveness")
                .running
                .maintenance,
            0,
            "parked waits must not hold maintenance workers"
        );

        let admitted = executor.submit_maintenance_async(
            roots[4].1.clone(),
            Lane::MaintenanceCommit,
            "fresh-configure-tail".to_string(),
            Box::new(|_| {
                std::thread::sleep(Duration::from_millis(150));
                Response::success("fresh-configure-tail", json!({ "drained": true }))
            }),
        );
        let response = tokio::time::timeout(Duration::from_secs(60), admitted)
            .await
            .expect("maintenance admission must not wait for deferred bash")
            .expect("executor maintenance response");
        assert!(response.success);
        let maintenance_released_by = Instant::now() + Duration::from_secs(60);
        loop {
            let running = executor
                .try_dispatch_liveness_snapshot()
                .expect("dispatch liveness")
                .running
                .maintenance;
            if running == 0 {
                break;
            }
            assert!(
                Instant::now() < maintenance_released_by,
                "configure tail must release its maintenance slot promptly"
            );
            tokio::time::sleep(Duration::from_millis(1)).await;
        }

        // Maintenance must complete while the commands are still held, not
        // merely finish faster than a wall-clock threshold on an idle machine.
        assert!(completion_rx.try_recv().is_err());
        assert_eq!(
            metrics
                .deferred_bash_waits_in_flight
                .load(Ordering::Relaxed),
            4
        );
        drop(releases);
        // Require each long command's ordinary terminal response and exact formatted text.
        for _ in 0..4 {
            let completion = tokio::time::timeout(Duration::from_secs(60), completion_rx.recv())
                .await
                .expect("deferred completion deadline")
                .expect("deferred completion");
            let result = completion.result.expect("terminal bash result");
            assert!(result.response.success);
            // No output: the reply is only the line naming the task.
            assert_eq!(
                result.text,
                format!(
                    "[task {}]",
                    result.response.data["task_id"].as_str().unwrap()
                )
            );
            tokio::time::timeout(Duration::from_secs(60), poll_touch_rx.recv())
                .await
                .expect("poll touch deadline")
                .expect("poll touch");
        }
        assert_eq!(
            metrics
                .deferred_bash_waits_in_flight
                .load(Ordering::Relaxed),
            0
        );
    }

    /// A deferred bash wait runs on the frame loop's single-threaded runtime.
    /// Reject task-state lock acquisitions on that thread, even if uncontended:
    /// another thread may be persisting JSON or spawning a fallback under the
    /// same lock. Scheduler delays are not evidence of a lock acquisition.
    #[tokio::test]
    async fn deferred_bash_wait_does_not_block_the_frame_loop_on_task_state_lock() {
        assert_deferred_wait_entrypoint(test_support::test_ctx(), "sleep 2", None).await;
    }

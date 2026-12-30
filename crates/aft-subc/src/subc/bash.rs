//! Deferred bash orchestration and trust-gated shell helpers for subc route calls.

use crate::bash_background::{BashHintNames, TaskIdentityAuth};

mod admission;
pub use admission::submit_deferred_bash;
mod harness_display;
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod program_door;

#[cfg(all(test, unix))]
#[path = "bash_keepalive_tests.rs"]
mod keepalive_wait_tests;
pub(super) mod program_approval;

#[path = "bash_handoff.rs"]
mod retained_handoff;
use retained_handoff::background_handoff_frame;
pub(super) use retained_handoff::{
    background_handoff_result, person_detach_message, DisplayHandoff,
};

use super::awaited_work::{
    finalize_timed_promotion_reply, promoted_task, set_awaited_handoff_text,
    Promotion as AwaitedPromotion,
};
use super::*;
mod finished_reply;
mod handoff;
mod held_wait;
mod wait_limit;
pub(super) use self::finished_reply::deliver_bash_completion;
use self::finished_reply::{bash_result_from_response, observe_completed_bash_result};
pub(super) use self::handoff::build_drain_detach_reply;
use self::held_wait::{
    finish_bash_poll_done, foreground_bash_poll_interval, observe_deferred_bash_wait,
    send_bash_deferred_completion, DeferredWaitObservation,
};
use self::wait_limit::{unread_wait_limit_message, BlockingCapHandoff};
#[cfg(all(test, unix))]
mod managed_chat_tests;
#[cfg(all(test, unix))]
mod step_order_tests;

#[derive(Clone)]
pub struct BashWaitCancel {
    pub keepalive: Option<crate::tool_progress::Progress>,
    pub speech_seed: Option<super::speech_startup::Launch>,
    pub run_scope: Option<Arc<super::run_scope::RunScope>>,
    pub scope: Option<subc_protocol::scope::ScopeStamp>,
    pub late_results: bool,
    /// The call-ledger carrier to record this call under when it is not the
    /// spawn principal's own id: a codemode program's call runs with its head
    /// agent's principal, but its ledger rows belong to the run route that sent
    /// it, so `late_results` and `tool.withdraw` on that route find them.
    pub ledger_carrier: Option<String>,
    pub connection: PersistentCancelSignal,
    pub route: PersistentCancelSignal,
    /// Open while the daemon drains this module; a foreground wait that sees it
    /// detaches its command into a background task and answers at once.
    pub drain: drain::ModuleDrainWindow,
}

impl BashWaitCancel {
    async fn cancelled(&self) {
        tokio::select! {
            _ = self.connection.cancelled() => {}
            _ = self.route.cancelled() => {}
        }
    }
}

pub struct RouteBashCancel {
    pub(super) token: PersistentCancelSignal,
    pub(super) active_waits: usize,
}

impl RouteBashCancel {
    pub(super) fn wait_signal(&self, reply_custody: bool) -> PersistentCancelSignal {
        if reply_custody {
            // Losing the route must not stop observation of the command's
            // exit and output for the late-results feed.
            // Explicit stops and scope end still act on the call or task.
            PersistentCancelSignal::new()
        } else {
            self.token.clone()
        }
    }
}

pub(super) struct BashElicitationPlan {
    pub(super) command: String,
    pub(super) asks: Vec<crate::bash_permissions::PermissionAsk>,
    pub(super) grants: Vec<String>,
}

pub struct BashDeferredCompletion {
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    result: Option<ToolCallResult>,
    held_frame: Option<WriterFrame>,
    display_handoff: Option<DisplayHandoff>,
    fatal: bool,
    /// True for the completion that removes the held request and decrements its
    /// root and route wait counts. A panic observed after a deadline reply sets
    /// this false because that reply already settled those counts.
    settles_hold: bool,
}

impl BashDeferredCompletion {
    pub(super) fn request(&self) -> (RouteChannel, u64) {
        (self.route, self.corr)
    }
}

#[cfg(any(test, all(unix, feature = "test-hooks")))]
impl BashDeferredCompletion {
    pub fn response_for_test(&self) -> &Response {
        &self
            .result
            .as_ref()
            .expect("bash completion result")
            .response
    }

    /// The text the caller sees, or `None` for a completion that carries no
    /// result (the call was already answered elsewhere, or cancelled).
    pub fn text_for_test(&self) -> Option<&str> {
        self.result.as_ref().map(|result| result.text.as_str())
    }

    #[cfg(test)]
    pub(super) fn reply_frame_for_test(
        &self,
        policy: super::wire::ToolResponsePolicy,
    ) -> super::wire::WriterFrame {
        build_tool_response_frame(
            self.ver,
            self.route,
            self.corr,
            self.flags,
            self.result.as_ref().expect("bash completion result"),
            policy,
        )
        .unwrap()
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct BashTranslatedSettings {
    background: bool,
    pty: bool,
    wait: bool,
    block_to_completion: bool,
    structured_output: bool,
    timeout: Option<u64>,
}

enum BashSpawnControl {
    Immediate,
    Foreground {
        task_id: String,
        session_id: String,
        project_root: Option<PathBuf>,
        storage_dir: PathBuf,
        deadline: Instant,
        block_to_completion: bool,
        structured_output: bool,
        /// Held-call diagnostics retain the requested blocking mode even if
        /// a deadline returns a still-running task to the caller.
        blocking_intent: bool,
        timeout: Option<u64>,
        wait_window_ms: u64,
        detach_on_user_message: bool,
        worker_session: bool,
        /// The configured wait limit bounding a blocking call in any session
        /// (`wait: true` or `block_to_completion`).
        worker_cap_ms: Option<u64>,
        /// Cached before polling so the reply watchdog never needs task locks.
        blocking_handoff_response: Option<BlockingCapHandoff>,
        /// For a blocking call: the instant its wait hands a remote task back
        /// to the background, and that wait in milliseconds from when the
        /// call arrived (see `remote_block_handback_ms`).
        remote_handback: Option<(Instant, u64)>,
    },
}

enum BashPollControl {
    Done,
    HandedOff,
    AwaitedHandback,
    Promote,
    Wait,
    /// The module loop already answered the call; the poll changed nothing.
    Abandoned,
}

/// Ends a poll job that found its call already answered by the module loop,
/// without touching the task or its wait registration (the loop owns both).
fn abandon_bash_poll(
    request_id: String,
    control_tx: &mut Option<oneshot::Sender<BashPollControl>>,
) -> Response {
    if let Some(tx) = control_tx.take() {
        let _ = tx.send(BashPollControl::Abandoned);
    }
    Response::success(request_id, json!({ "subc_bash_step": "abandoned" }))
}

/// Ends the wait registration a foreground bash call holds for its task.
fn release_wait_registration(
    registry: &crate::bash_background::BgTaskRegistry,
    session_id: &str,
    task_id: &str,
    wait_mode: bool,
) {
    if wait_mode {
        registry.end_wait_mode_session(session_id, task_id);
    } else {
        registry.unregister_foreground_task(session_id, task_id);
    }
}

#[cfg(test)]
mod progress_lifetime_tests {
    use super::*;

    #[test]
    fn progress_record_is_cleared_when_held_call_is_removed_or_abandoned() {
        let context = super::super::test_support::test_ctx();
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        for removed in [true, false] {
            let calls = drain::HeldBashCalls::default();
            calls.insert(route, 1);
            calls.record_progress(route, 1, &context, "progress-lifetime");
            assert!(context.request_handles_progress("progress-lifetime"));
            if removed {
                calls.remove(route, 1);
            }
            drop(calls);
            assert!(!context.request_handles_progress("progress-lifetime"));
        }
    }

    #[test]
    fn cancelling_before_a_detach_target_clears_progress_but_keeps_the_hold() {
        let context = super::super::test_support::test_ctx();
        let calls = drain::HeldBashCalls::default();
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        calls.insert(route, 1);
        calls.record_progress(route, 1, &context, "cancelled-progress");
        assert!(context.request_handles_progress("cancelled-progress"));
        assert!(calls.request_cancel(route, 1));
        assert!(!context.request_handles_progress("cancelled-progress"));
        assert_eq!(calls.phase(route, 1), Some(drain::BashHoldPhase::Spawning));
    }

    #[test]
    fn retiring_a_route_prevents_late_cleanup_from_erasing_reused_id_progress() {
        let context = super::super::test_support::test_ctx();
        let calls = drain::HeldBashCalls::default();
        let old_route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        let new_route = RouteChannel {
            channel: 1,
            epoch: 2,
        };
        calls.insert(old_route, 1);
        calls.record_progress(old_route, 1, &context, "subc-1-1");
        calls.clear_progress_for_route(old_route);
        assert!(!context.request_handles_progress("subc-1-1"));
        calls.insert(new_route, 1);
        calls.record_progress(new_route, 1, &context, "subc-1-1");
        calls.remove(old_route, 1);
        assert!(context.request_handles_progress("subc-1-1"));
        calls.remove(new_route, 1);
        assert!(!context.request_handles_progress("subc-1-1"));
    }

    #[test]
    fn connection_cleanup_clears_progress_while_response_tasks_retain_metrics() {
        let context = super::super::test_support::test_ctx();
        let metrics = Arc::new(DispatchPathMetrics::new());
        let lifetime = drain::ProgressLifetimeGuard::new(Arc::clone(&metrics));
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        metrics.held_bash_calls.insert(route, 1);
        metrics
            .held_bash_calls
            .record_progress(route, 1, &context, "connection-progress");
        assert!(context.request_handles_progress("connection-progress"));
        drop(lifetime);
        assert!(!context.request_handles_progress("connection-progress"));
        assert_eq!(
            metrics.held_bash_calls.phase(route, 1),
            Some(drain::BashHoldPhase::Spawning)
        );
    }
}

#[cfg(all(test, unix))]
mod frame_loop_lock_tests {
    use super::*;
    #[cfg(not(target_os = "linux"))]
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;

    #[tokio::test]
    async fn module_drain_keeps_live_capture_when_stale_replay_loses_registration() {
        let (dir, registry, task) =
            aft_engine::test_bridge::bash_remote::remote_support::captured_task_after_losing_replay_for_test();
        let root = ProjectRootId::from_path(dir.path()).unwrap();
        let cached = registry.drain_reply_cache(&task.task_id(), &task.session_id());
        let metrics = DispatchPathMetrics::new();
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        metrics.held_bash_calls.insert(route, 1);
        metrics
            .held_bash_calls
            .set_phase(route, 1, drain::BashHoldPhase::Wait);
        metrics.held_bash_calls.set_detach_target(
            route,
            1,
            drain::BashDetachTarget {
                reply_cache: cached.clone(),
                run_scoped: true,
                task_id: task.task_id().to_owned(),
                session_id: task.session_id().to_owned(),
                wait_mode: false,
                worker_session: false,
                server_completion: false,
                late_results: false,
                registry: registry.clone(),
                request_id: "losing-replay".into(),
                ver: PROTOCOL_VERSION,
                flags: Flags::new(false, Priority::Passive, false),
                format_context: Default::default(),
            },
        );
        let routes = HashMap::from([(
            route,
            super::super::test_support::route_identity(&root, &task.session_id()),
        )]);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
        let state = task.test_state().lock().unwrap();
        assert!(state.metadata().remote.as_ref().unwrap().accepted);
        let no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
        let reply = answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, true);
        tokio::pin!(reply);
        let answered = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(reply.as_mut(), cx))
        })
        .await;
        assert!(
            matches!(answered, std::task::Poll::Ready(Ok(1))),
            "drain must not wait on task state: {answered:?}"
        );
        let frame = writer_rx.try_recv().expect("drain frame").frame;
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(
            body["structuredContent"]["status"], "running",
            "losing replay rewound capture: {body}"
        );
        assert!(
            !body.to_string().contains(REMOTE_INPUT_CAPTURE_WARNING),
            "{body}"
        );
        assert!(
            !body.to_string().contains("stale pre-capture replay"),
            "{body}"
        );
        let published = cached.snapshot();
        assert_eq!(published.inputs_captured, Some(true));
        assert_eq!(
            published.execution_note.as_deref(),
            Some("live input capture recorded")
        );
        assert_eq!(published.deadline.unwrap().0.limit_ms, 60_000);
        drop(no_task_locks);
        drop(state);
    }

    #[tokio::test]
    async fn module_drain_reports_uncaptured_terminal_before_output_rendering() {
        for refused in [true, false] {
            let fixture = aft_engine::test_bridge::bash_remote::remote_support::uncaptured_terminal_before_render_for_test(refused);
            let root = ProjectRootId::from_path(fixture.dir().path()).unwrap();
            let task = &fixture.task();
            let cached = fixture
                .registry()
                .drain_reply_cache(&task.task_id(), &task.session_id());
            let published = cached.snapshot();
            assert_eq!(published.inputs_captured, Some(false));
            assert!(
                published
                    .uncaptured_terminal_facts
                    .as_ref()
                    .is_some_and(|snapshot| snapshot.info.status
                        == crate::bash_background::BgTaskStatus::Failed),
                "finished facts must accompany terminal metadata"
            );
            assert!(
                published.uncaptured_terminal.is_none(),
                "the terminal renderer must still be gated"
            );
            let metrics = DispatchPathMetrics::new();
            let route = RouteChannel {
                channel: 1,
                epoch: 1,
            };
            metrics.held_bash_calls.insert(route, 1);
            metrics
                .held_bash_calls
                .set_phase(route, 1, drain::BashHoldPhase::Wait);
            metrics.held_bash_calls.set_detach_target(
                route,
                1,
                drain::BashDetachTarget {
                    reply_cache: cached,
                    run_scoped: true,
                    task_id: task.task_id().to_owned(),
                    session_id: task.session_id().to_owned(),
                    wait_mode: false,
                    worker_session: false,
                    server_completion: false,
                    late_results: false,
                    registry: fixture.registry().clone(),
                    request_id: "terminal-before-render".into(),
                    ver: PROTOCOL_VERSION,
                    flags: Flags::new(false, Priority::Passive, false),
                    format_context: Default::default(),
                },
            );
            let routes = HashMap::from([(
                route,
                super::super::test_support::route_identity(&root, &task.session_id()),
            )]);
            let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
            let state = task.test_state().lock().unwrap();
            assert!(state.metadata().status.is_terminal());
            let no_task_locks =
                aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
            let reply =
                answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, true);
            tokio::pin!(reply);
            let answered = std::future::poll_fn(|cx| {
                std::task::Poll::Ready(std::future::Future::poll(reply.as_mut(), cx))
            })
            .await;
            assert!(
                matches!(answered, std::task::Poll::Ready(Ok(1))),
                "drain must not wait for rendering: {answered:?}"
            );
            let frame = writer_rx.try_recv().expect("terminal drain frame").frame;
            let body: Value = serde_json::from_slice(&frame.body).unwrap();
            assert_eq!(
                body["structuredContent"]["status"], "failed",
                "refused={refused}: {body}"
            );
            assert_eq!(
                body["structuredContent"]["exit_code"],
                if refused { Value::Null } else { json!(137) }
            );
            assert!(
                !body.to_string().contains(REMOTE_INPUT_CAPTURE_WARNING),
                "{body}"
            );
            assert!(
                !body
                    .to_string()
                    .contains("Detached because AFT is restarting"),
                "{body}"
            );
            if refused {
                assert_eq!(body["structuredContent"]["success"], false, "{body}");
                assert_eq!(
                    body["structuredContent"]["code"], "remote_unavailable",
                    "{body}"
                );
                assert!(body.to_string().contains("unreachable"), "{body}");
            } else {
                assert!(body.to_string().contains("remote signal 9"), "{body}");
            }
            drop(no_task_locks);
            drop(state);
        }
    }

    #[tokio::test]
    async fn due_remote_handback_check_never_locks_task_state_on_frame_loop() {
        let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
        let root = ProjectRootId::from_path(_dir.path()).unwrap();
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 2,
            read_cap: 1,
            actor_cap: 1,
            heavy_permits: 1,
            drr_quantum: 1,
        }));
        executor.register_actor(root.clone(), Arc::new(ctx));
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (completion_tx, mut completion_rx) = mpsc::channel(4);
        let (poll_touch_tx, _poll_touch_rx) = mpsc::channel(4);
        let _no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
        // A local task still has to be classified when the remote hand-back
        // deadline is due. That classification must stay on a worker thread.
        tokio::time::timeout(
            Duration::from_secs(60),
            run_deferred_bash_wait(
                executor,
                completion_tx,
                poll_touch_tx,
                metrics,
                RouteChannel {
                    channel: 1,
                    epoch: 1,
                },
                1,
                Flags::new(false, Priority::Passive, false),
                PROTOCOL_VERSION,
                root,
                "remote-handback-lock".into(),
                task.task_id().to_owned(),
                task.session_id().to_owned(),
                None,
                Some(_dir.path().into()),
                _dir.path().into(),
                Instant::now(),
                false,
                false,
                None,
                1,
                false,
                WaitLimitCaller::Primary,
                None,
                Some((Instant::now(), 0)),
                crate::subc_format::FormatContext::default(),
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
                Arc::new(drain::BashCallClaim::default()),
                None,
                true,
                false,
                crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
                None,
            ),
        )
        .await
        .expect("deferred wait hung");
        let completion = completion_rx.recv().await.unwrap();
        let response = completion.result.unwrap().response;
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["task_id"], task.task_id());
        assert_eq!(response.data["status"], "running");
    }

    #[tokio::test]
    async fn module_drain_reply_never_locks_task_state_on_frame_loop() {
        let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
        let root = ProjectRootId::from_path(_dir.path()).unwrap();
        let metrics = DispatchPathMetrics::new();
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        let claim = metrics.held_bash_calls.insert(route, 1);
        metrics
            .held_bash_calls
            .set_phase(route, 1, drain::BashHoldPhase::Wait);
        metrics.held_bash_calls.set_detach_target(
            route,
            1,
            drain::BashDetachTarget {
                reply_cache: ctx
                    .bash_background()
                    .drain_reply_cache(&task.task_id(), &task.session_id()),
                run_scoped: true,
                task_id: task.task_id().to_owned(),
                session_id: task.session_id().to_owned(),
                wait_mode: false,
                worker_session: false,
                server_completion: false,
                late_results: false,
                registry: ctx.bash_background().clone(),
                request_id: "drain-lock".into(),
                ver: PROTOCOL_VERSION,
                flags: Flags::new(false, Priority::Passive, false),
                format_context: crate::subc_format::FormatContext::default(),
            },
        );
        let routes = HashMap::from([(
            route,
            super::super::test_support::route_identity(&root, &task.session_id()),
        )]);
        let (writer_tx, mut writer_rx) = mpsc::channel::<WriterFrame>(4);
        let registry = ctx.bash_background();
        let initial_note = crate::commands::bash_orchestrate::kill_deadline_note(
            registry,
            &task.task_id(),
            &task.session_id(),
            false,
        );
        // Renew after registering the detach target: drain must see the new
        // deadline even when the update did not need a durable metadata write.
        registry
            .renew_hard_kill(
                &task.task_id(),
                &task.session_id(),
                Duration::from_secs(3600),
            )
            .unwrap();
        registry
            .renew_hard_kill(
                &task.task_id(),
                &task.session_id(),
                Duration::from_secs(3601),
            )
            .unwrap();
        let expected = stateful_module_drain_reply_for_test(
            registry,
            &task.task_id(),
            &task.session_id(),
            "drain-lock",
            false,
            false,
        );
        assert_ne!(
            initial_note,
            crate::commands::bash_orchestrate::kill_deadline_note(
                registry,
                &task.task_id(),
                &task.session_id(),
                false
            )
        );
        let _state = task.test_state().lock().unwrap();
        let _no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();
        // The frame loop awaits this function directly. It must be ready even
        // while task state is unavailable, not merely offload a blocking read
        // and leave the module loop waiting for that worker.
        let reply = answer_held_bash_calls_from_module_loop(&writer_tx, &routes, &metrics, true);
        tokio::pin!(reply);
        let answered = std::future::poll_fn(|cx| {
            std::task::Poll::Ready(std::future::Future::poll(reply.as_mut(), cx))
        })
        .await;
        assert!(
            matches!(answered, std::task::Poll::Ready(Ok(1))),
            "drain reply waited on task state: {answered:?}"
        );
        let frame = writer_rx.recv().await.unwrap().frame;
        let body: Value = serde_json::from_slice(&frame.body).unwrap();
        assert_eq!(body["structuredContent"]["task_id"], task.task_id());
        assert_eq!(body["structuredContent"]["status"], "running");
        assert_eq!(
            body["structuredContent"]["output"], expected.data["output"],
            "drain must preserve the state-reading reply byte for byte"
        );
        assert_eq!(
            body["content"][0]["text"],
            bash_result_from_response(expected, &Default::default()).text
        );
        assert!(claim.claimed_by_module_loop());
        assert!(writer_rx.try_recv().is_err(), "exactly one reply");
    }
}

#[cfg(test)]
fn stateful_module_drain_reply_for_test(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session_id: &str,
    request_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
) -> Response {
    let response = Response::success(
        request_id,
        json!({
            "output": format!("{}{}",
                crate::commands::bash_orchestrate::format_module_drain_detach_message(task_id, worker_session, bash_watch_available, BashHintNames::CATALOG),
                crate::commands::bash_orchestrate::kill_deadline_note(registry, task_id, session_id, worker_session)),
            "task_id": task_id,
            "status": "running",
        }),
    );
    crate::commands::bash_orchestrate::with_runon_capture_state(
        registry, task_id, session_id, response,
    )
}

#[cfg(test)]
mod default_kill_tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn a02_observation_polls_the_live_child_once() {
        let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
        let child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .unwrap();
        *task.test_lock_state().unwrap().runtime_mut() =
            aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(Some(child.into()));
        let registry = ctx.bash_background();
        let observation = observe_deferred_bash_wait(
            registry.clone(),
            task.task_id().to_owned(),
            task.session_id().to_owned(),
            false,
            false,
            None,
            None,
        )
        .await;
        let polls = aft_engine::test_bridge::bash_remote::child_polls(&registry);
        if let aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(Some(mut child)) =
            std::mem::replace(
                task.test_lock_state().unwrap().runtime_mut(),
                aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(None),
            )
        {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        assert!(!observation.target_finished);
        assert_eq!(polls, 1, "each observation must poll the actual child");
    }

    /// A held call observes its task once per poll interval (and on every
    /// terminal transition in the registry). Those observations must not
    /// build task snapshots, which open task files on disk: with many held
    /// calls, per-observation snapshots kept the blocking pool busy.
    #[cfg(unix)]
    #[tokio::test]
    async fn deferred_wait_observations_build_no_snapshots() {
        const OBSERVATIONS: u64 = 50;
        let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
        let child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .unwrap();
        *task.test_lock_state().unwrap().runtime_mut() =
            aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(Some(child.into()));
        let registry = ctx.bash_background();
        let snapshots_before = aft_engine::test_bridge::bash_remote::snapshots_built(&registry);
        let mut finished = 0;
        for _ in 0..OBSERVATIONS {
            let observation = observe_deferred_bash_wait(
                registry.clone(),
                task.task_id().to_owned(),
                task.session_id().to_owned(),
                false,
                false,
                None,
                None,
            )
            .await;
            finished += u64::from(observation.target_finished);
        }
        let polls = aft_engine::test_bridge::bash_remote::child_polls(&registry);
        let snapshots =
            aft_engine::test_bridge::bash_remote::snapshots_built(&registry) - snapshots_before;
        // End the child while it is still running, then check that a finished
        // task is reported finished without a snapshot either.
        if let aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(Some(mut child)) =
            std::mem::replace(
                task.test_lock_state().unwrap().runtime_mut(),
                aft_engine::test_bridge::bash_remote::TaskRuntime::Piped(None),
            )
        {
            child.kill().unwrap();
            child.wait().unwrap();
        }
        task.test_lock_state().unwrap().metadata_mut().status =
            crate::protocol::BgTaskStatus::Completed;
        let terminal = observe_deferred_bash_wait(
            registry.clone(),
            task.task_id().to_owned(),
            task.session_id().to_owned(),
            false,
            false,
            None,
            None,
        )
        .await;
        let missing = observe_deferred_bash_wait(
            registry.clone(),
            "bash-00000000000000ff".into(),
            task.session_id().to_owned(),
            false,
            false,
            None,
            None,
        )
        .await;
        let snapshots_total =
            aft_engine::test_bridge::bash_remote::snapshots_built(&registry) - snapshots_before;
        eprintln!(
            "deferred wait observations={OBSERVATIONS} child_polls={polls} snapshots={snapshots_total}"
        );
        assert_eq!(finished, 0, "a running task was reported finished");
        assert_eq!(polls, OBSERVATIONS, "each observation must poll the child");
        assert_eq!(snapshots, 0, "running-task observations built snapshots");
        assert!(terminal.target_finished);
        assert!(missing.target_finished, "an unknown task ends the wait");
        assert_eq!(snapshots_total, 0, "observations built snapshots");
    }

    async fn deferred_wait_limit(worker_session: bool, explicit_timeout: Option<u64>) -> u64 {
        let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(explicit_timeout);
        let registry = ctx.bash_background();
        registry.begin_wait_mode_session(&task.session_id(), &task.task_id());
        assert!(registry.signal_wait_mode_detach(&task.session_id()));
        let observation = observe_deferred_bash_wait(
            registry.clone(),
            task.task_id().to_owned(),
            task.session_id().to_owned(),
            true,
            worker_session,
            Some(Duration::from_millis(1_800_000)),
            None,
        )
        .await;
        assert!(!observation.target_finished);
        assert!(observation.detach_pending);
        registry.end_wait_mode_session(&task.session_id(), &task.task_id());
        registry
            .hard_kill_deadline(&task.task_id(), &task.session_id())
            .unwrap()
            .limit_ms
    }

    #[tokio::test]
    async fn head_deferred_wait_preserves_default_hard_kill() {
        assert_eq!(deferred_wait_limit(false, None).await, 1_800_000);
    }

    #[tokio::test]
    async fn worker_deferred_wait_renews_default_hard_kill() {
        assert!(deferred_wait_limit(true, None).await >= 1_801_900);
    }

    #[tokio::test]
    async fn worker_deferred_wait_preserves_explicit_hard_kill() {
        assert_eq!(deferred_wait_limit(true, Some(45_000)).await, 45_000);
    }

    const CAP_HANDOFF_CASES: [(WaitLimitCaller, &str); 3] = [
        (
            WaitLimitCaller::Primary,
            "A completion notice will bring the result.",
        ),
        (
            WaitLimitCaller::PluginWorker,
            "It won't wake you when it finishes. Wait for it again to keep waiting",
        ),
        (
            WaitLimitCaller::RunnerWorker,
            "Its result reaches you when it ends, even after you end your turn.",
        ),
    ];

    #[test]
    fn blocking_cap_handoff_is_worded_for_the_caller() {
        let (_dir, ctx, task) = crate::tools_test_support::wait_fixture(None);
        for (caller, guidance) in CAP_HANDOFF_CASES {
            let response = wait_limit::blocking_cap_handoff_response(
                ctx.bash_background(),
                task.task_id(),
                task.session_id(),
                "cap-handoff",
                1_800_000,
                caller,
                caller.is_worker(),
                BashHintNames::CATALOG,
                false,
            );
            assert!(response.success, "{response:?}");
            assert_eq!(
                response.data["task_id"].as_str(),
                Some(task.task_id()),
                "cap handoff keeps the task id: {response:?}"
            );
            assert_eq!(response.data["status"], "running");
            let output = response.data["output"]
                .as_str()
                .expect("cap handoff has output");
            assert_cap_handoff_guidance(output, guidance);
        }
    }

    #[test]
    fn startup_deadline_cap_handoff_is_worded_for_the_caller() {
        let executor = Executor::new();
        let (_dir, root) = super::super::test_support::test_root("bash-startup-cap-role");
        for (caller, guidance) in CAP_HANDOFF_CASES {
            let response = startup_deadline_response(
                "deadline-cap",
                &crate::bash_background::StartupOutcome::Task("bash-deadline-cap".into()),
                200,
                Some(1_800_000),
                false,
                caller,
                caller.is_worker(),
                BashHintNames::CATALOG,
                &executor,
                &root,
                &JobCancellation::new(),
                true,
                crate::bash_background::BashStartupStep::Admission,
                false,
            );
            assert!(response.success, "{response:?}");
            let output = response.data["output"]
                .as_str()
                .expect("cap handoff has output");
            assert_cap_handoff_guidance(output, guidance);
        }
    }

    #[test]
    fn bash_hint_names_survive_the_startup_deadline_handoff() {
        let executor = Executor::new();
        let (_dir, root) = super::super::test_support::test_root("bash-startup-hint-names");
        for (harness, task_arg) in [
            ("pi", "task_id"),
            ("opencode", "taskId"),
            ("runner", "taskId"),
        ] {
            let response = startup_deadline_response(
                "deadline-cap",
                &crate::bash_background::StartupOutcome::Task("bash-deadline-cap".into()),
                200,
                Some(1_800_000),
                false,
                WaitLimitCaller::PluginWorker,
                true,
                BashHintNames::for_harness_label(harness),
                &executor,
                &root,
                &JobCancellation::new(),
                true,
                crate::bash_background::BashStartupStep::Admission,
                false,
            );
            let output = response.data["output"]
                .as_str()
                .expect("handoff has output");
            assert!(
                output.contains(&format!(
                    "bash_status({{ {task_arg}: \"bash-deadline-cap\" }})"
                )),
                "{harness}: {output}"
            );
            assert!(
                output.contains(&format!(
                    "bash_kill({{ {task_arg}: \"bash-deadline-cap\" }})"
                )),
                "{harness}: {output}"
            );
        }
    }

    fn assert_cap_handoff_guidance(output: &str, expected: &str) {
        for (_, guidance) in CAP_HANDOFF_CASES {
            assert_eq!(output.contains(guidance), guidance == expected, "{output}");
        }
        assert!(!output.contains("bash.worker_wait_max_ms"), "{output}");
    }
}

/// Settles a held call off the executor and the module loop's thread, because
/// promotion writes task metadata and stopping a command can wait for its exit.
/// Drain detaches; an explicit Cancel stops a server-completion command.
pub(super) fn detach_held_bash_in_background(target: drain::BashDetachTarget, cancelled: bool) {
    tokio::task::spawn_blocking(move || detach_held_bash_sync(target, cancelled));
}

fn running_hold_route(identity: &RouteIdentity) -> bool {
    identity.call_mode == subc_protocol::call_mode::CallMode::Codemode
        && identity.held_reply
        && identity.tool_result_body
        && (identity.run_owner.is_some()
            || identity
                .scope
                .as_ref()
                .is_some_and(|scope| scope.kind == subc_protocol::scope::ScopeKind::Ephemeral))
}

/// The authenticated bind principals of the runners that host head agents
/// (Thalamus's runners and Broca), whose heads get a `background` launch
/// answered at once (see `submit_deferred_bash`): the runner wakes an idle
/// head when the completion notice arrives. Matched exactly: a harness label
/// or a module name that merely starts the same way never qualifies.
const BACKGROUND_HANDBACK_CARRIERS: [&str; 3] = [
    "reserved:thalamus-harness",
    "reserved:thalamus-pi",
    "reserved:broca",
];

/// Whether `identity` is a head agent's route on a runner that hosts heads:
/// a tool-provider v1 route bound under a head scope by one of
/// [`BACKGROUND_HANDBACK_CARRIERS`]. The route must be first-party, because
/// only first-party routes receive a task's completion notice; a codemode
/// call acting for its owner has its own rule and never qualifies here.
fn runner_head_route(identity: &RouteIdentity) -> bool {
    let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
        principal_id: Some(principal),
        ..
    } = &identity.spawn_principal
    else {
        return false;
    };
    identity.role == super::tool_provider::RouteRole::ToolProviderV1
        && matches!(identity.trust, BindTrust::FirstParty)
        && identity.run_owner.is_none()
        && identity
            .scope
            .as_ref()
            .is_some_and(|scope| scope.kind == subc_protocol::scope::ScopeKind::Head)
        && BACKGROUND_HANDBACK_CARRIERS.contains(&principal.as_str())
}

async fn running_hold_frame(
    target: &drain::BashDetachTarget,
    route: RouteChannel,
    corr: u64,
    include_structured: bool,
) -> Result<Option<WriterFrame>, SubcError> {
    use cortexkit_role_tool_provider::result::held_reasons::RUNNING;
    let frame = wire::build_held_frame(
        target.ver,
        route,
        corr,
        target.flags,
        RUNNING,
        Some(json!({"task_id": target.task_id})),
    )?;
    let registry = target.registry.clone();
    let task = target.task_id.clone();
    let body = retained_release_body(&frame, target)?;
    let persisted = tokio::task::spawn_blocking(move || {
        registry.hold_running_call(&task, &body, include_structured)
    })
    .await;
    match persisted {
        Ok(Ok(publish)) => Ok(publish.then(|| {
            let mut frame = WriterFrame::held(frame, RUNNING, false);
            frame.bash_display_handoff =
                Some(DisplayHandoff::running(&target.registry, &target.task_id));
            frame
        })),
        error => {
            let registry = target.registry.clone();
            let task = target.task_id.clone();
            let session = target.session_id.clone();
            let _ = tokio::task::spawn_blocking(move || registry.kill(&task, &session)).await;
            log::warn!("call ledger running hold failed: {error:?}");
            Err(SubcError::WriterClosed)
        }
    }
}

fn retained_release_body(
    frame: &Frame,
    target: &drain::BashDetachTarget,
) -> Result<Vec<u8>, SubcError> {
    let mut body: serde_json::Value =
        serde_json::from_slice(&frame.body).map_err(SubcError::Json)?;
    body["_aft_release_watch_available"] = json!(target
        .format_context
        .bash_watch_available
        .unwrap_or(target.worker_session));
    serde_json::to_vec(&body).map_err(SubcError::Json)
}

fn detach_held_bash_sync(target: drain::BashDetachTarget, cancelled: bool) -> bool {
    let _availability = target.format_context.enter_reply_availability();
    let mut stopped = false;
    if cancelled && target.server_completion {
        stopped = target
            .registry
            .kill(&target.task_id, &target.session_id)
            .is_ok_and(|task| {
                let status = task.info.status;
                status.is_terminal() && status != crate::protocol::BgTaskStatus::FateUnknown
            });
    } else if target.run_scoped {
        // A run's carrier can reconnect without ending the run. Leave its
        // process alive until the daemon's scope.describe response confirms the run ended; the
        // command's normal hard timeout still applies while confirmation waits.
    } else if !cancelled
        && target
            .registry
            .notice_metadata(&target.task_id)
            .is_some_and(|task| task.notify_on_completion)
    {
        // Saving the call's detach already made it a background task, before
        // the reply left. Doing that again could mark a notice that was
        // delivered since as undelivered.
    } else if let Err(error) = target.registry.promote(&target.task_id, &target.session_id) {
        // Runs on a shared blocking-pool thread; tag with the task's session.
        crate::log_ctx::with_session(Some(target.session_id.clone()), || {
            crate::slog_warn!(
                "subc attach: bash background handoff failed task_id={:?} session={:?} error={:?}",
                target.task_id,
                target.session_id,
                error
            );
        });
    } else if cancelled {
        // The caller saw only the cancellation; name the still-running task
        // on the session's next bash call.
        target
            .registry
            .note_cancelled_call(&target.task_id, &target.session_id);
    }
    release_wait_registration(
        &target.registry,
        &target.session_id,
        &target.task_id,
        target.wait_mode,
    );
    stopped
}

/// Answers the held bash calls the module loop must answer itself (see
/// [`drain::HeldBashCalls::claim_for_module_loop`]). A drained call gets the
/// same detached response its own wait loop would have sent. A cancelled call
/// gets the usual `cancelled` error and stops its server-completion command;
/// older timed waits instead hand the command to the background for later
/// completion delivery. Returns how many calls were answered.
pub async fn answer_held_bash_calls_from_module_loop(
    tx: &WriterSender,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    metrics: &DispatchPathMetrics,
    drain_due: bool,
) -> Result<usize, SubcError> {
    let claimed = metrics.held_bash_calls.claim_for_module_loop(drain_due);
    let answered = claimed.len();
    for (route, corr, target, reason) in claimed {
        log::info!(
            "subc attach: answered held bash call {} on route {route} corr={corr} from the module loop (reason={reason:?}); task {} {}",
            target.request_id,
            target.task_id,
            held_bash_handoff_action(target.server_completion, target.run_scoped, reason)
        );
        let frame: Option<WriterFrame> = match (reason, routes.get(&route)) {
            (_, None) => None,
            (drain::BashLoopAnswer::Drain, Some(identity))
                if target.server_completion && running_hold_route(identity) =>
            {
                running_hold_frame(
                    &target,
                    route,
                    corr,
                    !matches!(identity.trust, BindTrust::Untrusted),
                )
                .await?
            }
            (drain::BashLoopAnswer::Drain, Some(identity)) if target.server_completion => {
                Some(build_drain_detach_reply(&target, identity, route, corr)?)
            }
            (drain::BashLoopAnswer::Drain, Some(identity)) => Some(background_handoff_frame(
                &target,
                identity,
                route,
                corr,
                crate::commands::bash_orchestrate::format_module_drain_detach_message(
                    &target.task_id,
                    target.worker_session,
                    target
                        .format_context
                        .bash_watch_available
                        .unwrap_or(target.worker_session),
                    target.format_context.bash_hint_names,
                ),
            )?),
            (drain::BashLoopAnswer::Cancel, Some(_)) => Some(
                Frame::build_with_version(
                    target.ver,
                    FrameType::Error,
                    target.flags,
                    route.channel,
                    route.epoch,
                    corr,
                    serde_json::to_vec(
                        &ErrorBody::new("cancelled", "request cancelled")
                            .with_detail(json!({"task_id": target.task_id})),
                    )
                    .map_err(SubcError::Json)?,
                )
                .map_err(SubcError::FrameBuild)?
                .into(),
            ),
        };
        let observation = metrics
            .step_order
            .handoff(route, corr)
            .then(|| Arc::clone(&metrics.step_order));
        tokio::task::spawn_blocking(move || {
            if detach_held_bash_sync(target, matches!(reason, drain::BashLoopAnswer::Cancel)) {
                if let Some(step_order) = observation {
                    step_order.stopped_after_handoff(route, corr);
                }
            }
        });
        if let Some(frame) = frame {
            send_reliable_writer_frame(tx, metrics, frame, "held bash answer").await?;
        }
    }
    Ok(answered)
}

fn held_bash_handoff_action(
    server_completion: bool,
    run_scoped: bool,
    reason: drain::BashLoopAnswer,
) -> &'static str {
    if matches!(reason, drain::BashLoopAnswer::Cancel) && server_completion {
        "is being stopped because the call was cancelled"
    } else if run_scoped {
        "remains governed by its run scope"
    } else {
        "keeps running in the background"
    }
}

/// Answers a held bash call that `tool.yield` handed back (see
/// [`drain::HeldBashCalls::claim_for_yield`]). The reply names the task the
/// command now runs as, in the words a foreground wait gets when a user
/// message detaches it. The command is promoted, never killed: it keeps
/// running as an ordinary background task, and its completion reaches the
/// launching session as a notice like any background task's.
pub(super) async fn answer_yielded_bash_call(
    tx: &WriterSender,
    identity: &RouteIdentity,
    metrics: &DispatchPathMetrics,
    route: RouteChannel,
    corr: u64,
    target: drain::BashDetachTarget,
    restart: bool,
) -> Result<(), SubcError> {
    if restart {
        let detail = Some(json!({"task_id": target.task_id}));
        let frame =
            super::call_yield::restart_held_frame(target.ver, route, corr, target.flags, detail)?;
        // The conformance kit expects a first reply that did not answer a
        // yield. Its synthetic restart trigger still uses the real task and
        // ledger hold, but emits the ordinary running-held first reply.
        #[cfg(feature = "test-hooks")]
        let frame = if runner_head_route(identity)
            && std::env::var_os("AFT_TEST_CONFORMANCE_BASH_WAIT_READY").is_some_and(|dir| {
                PathBuf::from(dir)
                    .join(format!(
                        "{}-{}-{corr}.held-release",
                        route.channel, route.epoch
                    ))
                    .is_file()
            }) {
            WriterFrame::held(
                wire::build_held_frame(
                    target.ver,
                    route,
                    corr,
                    target.flags,
                    "running",
                    Some(json!({"task_id": target.task_id})),
                )?,
                "running",
                false,
            )
        } else {
            frame
        };
        let registry = target.registry.clone();
        let task = target.task_id.clone();
        let body = retained_release_body(&frame, &target)?;
        let structured = !matches!(identity.trust, BindTrust::Untrusted);
        let persisted = tokio::task::spawn_blocking(move || {
            registry.hold_running_call(&task, &body, structured)
        })
        .await;
        let frame = match persisted {
            Ok(Ok(_)) => {
                // A person's message may later release this hold through the
                // ledger; keep what its live handoff reply is built from.
                metrics
                    .held_bash_calls
                    .remember_restart_hold(target.clone());
                let mut frame = frame;
                frame.bash_display_handoff =
                    Some(DisplayHandoff::running(&target.registry, &target.task_id));
                frame
            }
            error => {
                log::warn!("runner restart hold failed: {error:?}");
                let registry = target.registry.clone();
                let task = target.task_id.clone();
                let session = target.session_id.clone();
                let unknown = tokio::task::spawn_blocking(move || {
                    registry.unknown_bash_result_for_task(&task, &session)
                })
                .await
                .unwrap_or_else(|_| {
                    crate::db::call_ledger::unknown_bash_result(&target.task_id, None, "")
                });
                Frame::build_with_version(
                    target.ver,
                    unknown.ty,
                    target.flags,
                    route.channel,
                    route.epoch,
                    corr,
                    unknown.body,
                )
                .map_err(SubcError::FrameBuild)?
                .into()
            }
        };
        // Keep the task foreground to avoid a session notice that would
        // duplicate the result delivered through the call ledger.
        release_wait_registration(
            &target.registry,
            &target.session_id,
            &target.task_id,
            target.wait_mode,
        );
        return send_reliable_writer_frame(tx, metrics, frame, "yielded bash hold").await;
    }
    let frame = background_handoff_frame(
        &target,
        identity,
        route,
        corr,
        person_detach_message(&target),
    )?;
    log::info!(
        "subc attach: handed back bash call {} on route {route} corr={corr} for tool.yield; task {} keeps running in the background",
        target.request_id,
        target.task_id,
    );
    metrics.step_order.moved_to_background(route, corr);
    detach_held_bash_in_background(target, false);
    send_reliable_writer_frame(tx, metrics, frame, "yielded bash answer").await
}

fn bash_settings_from_translated(args: &serde_json::Map<String, Value>) -> BashTranslatedSettings {
    BashTranslatedSettings {
        background: args
            .get("background")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        pty: args.get("pty").and_then(Value::as_bool).unwrap_or(false),
        wait: args.get("wait").and_then(Value::as_bool).unwrap_or(false),
        block_to_completion: args
            .get("block_to_completion")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        structured_output: args
            .get("structured_output")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        timeout: args.get("timeout").and_then(Value::as_u64),
    }
}

pub(super) fn provider_shell_selector(name: &str, args: &mut serde_json::Map<String, Value>) {
    // The public selector distinguishes the `powershell` tool from default shell selection;
    // `shell: "bash"` is not part of the bash tool's argument grammar.
    if name == "powershell" {
        args.insert("shell".into(), json!("powershell"));
    } else {
        args.remove("shell");
    }
}

/// [`prepare_bash_elicitation_plan`] for a client bound as
/// [`BindTrust::Untrusted`], which stays inside the project. Such a client gets
/// no network folder outside the project's share, and the person isn't asked
/// for one.
pub(super) fn prepare_untrusted_bash_plan(
    arguments: &Value,
    project_root: &Path,
) -> Result<BashElicitationPlan, crate::subc_translate::TranslateError> {
    use aft_base::network_share::network_share_of;

    let plan = prepare_bash_elicitation_plan(arguments, project_root, true)?;
    // The scan of such a line stops at these folders and asks for nothing else.
    let share = plan
        .asks
        .iter()
        .flat_map(|ask| &ask.targets)
        .find(|target| {
            network_share_of(&target.path)
                .is_some_and(|share| network_share_of(project_root) != Some(share))
        });
    match share {
        Some(target) => Err(crate::subc_translate::TranslateError {
            code: "path_outside_root",
            message: format!(
                "path '{}' is outside the project root '{}'",
                target.path.display(),
                project_root.display()
            ),
        }),
        None => Ok(plan),
    }
}

pub(super) fn prepare_bash_elicitation_plan(
    arguments: &Value,
    project_root: &Path,
    sandboxed: bool,
) -> Result<BashElicitationPlan, crate::subc_translate::TranslateError> {
    let translated = crate::subc_translate::subc_translate("bash", arguments, project_root)?;
    let command = translated
        .args
        .get("command")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let workdir = translated
        .args
        .get("workdir")
        .and_then(Value::as_str)
        .map(PathBuf::from)
        .unwrap_or_else(|| project_root.to_path_buf());
    // The explicit PowerShell tool does not use POSIX syntax. Its commands cannot use the bash
    // scanner, so untrusted routes require a conservative exact-command ask.
    let asks = if translated.args.get("shell").and_then(Value::as_str) == Some("powershell") {
        vec![crate::bash_permissions::PermissionAsk {
            kind: crate::bash_permissions::PermissionKind::Bash,
            patterns: vec![command.clone()],
            always: Vec::new(),
            reason: None,
            unreadable: false,
            directories: None,
            copy_budget_only: false,
            targets: Vec::new(),
        }]
    } else if sandboxed && !translated.args.contains_key("runon") {
        crate::bash_permissions::scan::scan_with_project_root_for_sandbox(
            &command,
            project_root,
            &workdir,
        )
    } else {
        crate::bash_permissions::scan::scan_with_project_root(&command, project_root, &workdir)
    };
    let grants = permission_grants_for_retry(&asks);
    Ok(BashElicitationPlan {
        command,
        asks,
        grants,
    })
}

pub fn permission_grants_for_retry(asks: &[crate::bash_permissions::PermissionAsk]) -> Vec<String> {
    asks.iter()
        .flat_map(|ask| {
            if ask.always.is_empty() {
                ask.patterns.iter()
            } else {
                ask.always.iter()
            }
        })
        .cloned()
        .collect()
}

pub(super) fn finalized_bash_result(
    mut response: Response,
    ctx: &AppContext,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
    allow_bg_completions: bool,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
) -> ToolCallResult {
    let _availability = format_context.enter_reply_availability();
    response.notices.route = format_context.runner_notice.clone().map(|route| route as _);
    if let Some(wait) = response.data["task_id"]
        .as_str()
        .and_then(|id| ctx.bash_background().program_door_wait(id, session_id))
    {
        crate::commands::bash_orchestrate::append_program_door_wait(&mut response, &wait.line);
    }
    response.notices.reply_availability = format_context.reply_availability.clone();
    crate::subc::runner_notices::notice_templates::deliver(&mut response, None);
    if let Some(hint) = &format_context.bash_code_search_hint {
        let root = ctx.config().project_root.clone().unwrap_or_default();
        hint.deliver(&mut response, &root);
    }
    // The bash formatter never renders `bg_completions`, so formatting before finalization
    // yields the same text and lets the finalizer append the status bar to it.
    let mut text =
        crate::subc_format::format_response_with_context("bash", &response, format_context);
    // Observe before finalizing: the status bar the finalizer appends carries
    // moving counts that would make identical results hash differently.
    if let Some(repeat) = repeat {
        repeat.observe(ctx, &mut response, &mut text);
    }
    crate::response_finalize::finalize_redisplayed_bash_response(
        &mut response,
        &mut text,
        ctx,
        session_id,
        allow_bg_completions,
    );
    crate::response_finalize::append_bash_conflict_hint(
        &mut text,
        &response,
        ctx.bash_background(),
        session_id,
        "bash",
        format_context.bash_conflicts_tool,
    );
    ctx.bash_background().capture_display_reply(&response.data);
    ToolCallResult { text, response }
}

fn bash_background_launch_response(
    request_id: &str,
    task_id: &str,
    is_pty: bool,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
    deadline_note: &str,
) -> Response {
    Response::success(
        request_id,
        json!({
            "output": format!(
                "{}{deadline_note}",
                crate::commands::bash_orchestrate::format_background_launch(
                    task_id,
                    is_pty,
                    worker_session,
                    bash_watch_available,
                    hints,
                )
            ),
            "task_id": task_id,
            "status": "running",
            "mode": if is_pty { "pty" } else { "pipes" },
        }),
    )
}

// Large worktrees and busy runners can take time to capture inputs. Bound the
// acknowledgement wait at one minute, charged from receipt against any shorter
// command timeout rather than appended to the caller's existing budget.
const REMOTE_INPUT_CAPTURE_WAIT: Duration = Duration::from_secs(60);
use crate::commands::bash_orchestrate::{
    sync_input_advice, with_capture_warning, with_input_advice, WaitLimitCaller,
    REMOTE_INPUTS_COPIED_NOTE, REMOTE_INPUT_CAPTURE_WARNING,
};

/// Restart handoff text for a foreground call whose command keeps running.
/// Name the task and any build-server job in the text, since not all callers
/// receive structured fields.
pub(crate) fn format_detached_call_message(
    task_id: &str,
    remote: Option<&crate::bash_background::registry::remote::RemoteProgress>,
    input_advice: Option<&str>,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> String {
    let remote = remote
        .map(|progress| {
            format!(
                " {}",
                crate::commands::bash_orchestrate::remote_job_sentence(Some(progress))
            )
        })
        .unwrap_or_default();
    let capture = input_advice.map_or_else(String::new, |advice| format!("\n{advice}"));
    format!(
        "call detached; command still running in the background as {}\nDetached because AFT is restarting.{remote}{capture}",
        crate::commands::bash_orchestrate::format_background_handoff_tail(task_id, worker_session, bash_watch_available, hints),
    )
}

/// Hands a still-running foreground command to the background because the
/// module is about to restart. Same promotion as a user-message detach, so the
/// task keeps running, is persisted, and delivers its completion later.
pub(crate) fn detach_bash_for_module_drain(
    ctx: &AppContext,
    task_id: &str,
    session_id: &str,
    request_id: &str,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> Response {
    let response = match ctx.bash_background().promote_typed(task_id, session_id) {
        Ok(_) => {
            let snapshot = ctx
                .bash_background()
                .observed_status(task_id, session_id, 0);
            let output_path = snapshot
                .as_ref()
                .and_then(|task| task.output_path.as_deref());
            let stderr_path = snapshot
                .as_ref()
                .and_then(|task| task.stderr_path.as_deref());
            crate::slog_info!("bash drain detach persisted: task_id={task_id} output={output_path:?} stderr={stderr_path:?}");
            Response::success(
                request_id,
                json!({
                    "output": format!(
                        "{}{}\nOutput: {}",
                        crate::commands::bash_orchestrate::format_module_drain_detach_message(
                            task_id,
                            worker_session,
                            bash_watch_available,
                            hints,
                        ),
                        crate::commands::bash_orchestrate::kill_deadline_note(ctx.bash_background(), task_id, session_id, worker_session),
                        output_path.unwrap_or("unavailable")
                    ),
                    "task_id": task_id,
                    "status": "running",
                    "output_path": output_path,
                    "stderr_path": stderr_path,
                }),
            )
        }
        Err(message) if message.is_missing_task() => Response::error(
            request_id,
            "task_not_found",
            crate::commands::bash_status::format_unknown_task_message(task_id),
        ),
        Err(message) => Response::error(request_id, "execution_failed", message.to_string()),
    };
    crate::commands::bash_orchestrate::with_runon_capture_state(
        ctx.bash_background(),
        task_id,
        session_id,
        response,
    )
}

async fn warn_if_runon_capture_missing(
    registry: crate::bash_background::BgTaskRegistry,
    task_id: String,
    session: String,
    response: Response,
) -> Response {
    let fallback = copy_response(&response);
    tokio::task::spawn_blocking(move || {
        crate::commands::bash_orchestrate::with_runon_capture_state(
            &registry, &task_id, &session, response,
        )
    })
    .await
    .unwrap_or(fallback)
}

fn copy_response(response: &Response) -> Response {
    Response {
        id: response.id.clone(),
        success: response.success,
        data: response.data.clone(),
        notices: response.notices.clone(),
    }
}

/// Chooses a launch reply from state observed after dispatch returns. An accepted
/// background task gets a fresh task-handle response instead of reusing an older
/// `starting` response; foreground calls keep their normal wait path.
fn settled_runon_launch_reply(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    if registry.runon_inputs_captured(task_id, session) == Some(true) {
        if let Some(snapshot) = registry
            .observed_status(
                task_id,
                session,
                crate::bash_background::output::RUNNING_OUTPUT_PREVIEW_BYTES,
            )
            .filter(|snapshot| snapshot.remote_refusal.is_some())
        {
            let now = Instant::now();
            return match crate::commands::bash_orchestrate::decide_bash_step(
                snapshot,
                now,
                false,
                false,
                now,
                &response.id,
            ) {
                crate::commands::bash_orchestrate::BashStep::Done(reply) => Some(reply),
                _ => None,
            };
        }
        return background_runon.then(|| {
            let line = registry
                .runon_launch_state(task_id, session)
                .and_then(|launch| launch.admission_note);
            crate::commands::bash_orchestrate::with_waiting_line(
                accepted_runon_launch_reply(registry.remote_progress(task_id, session), response),
                line,
            )
        });
    }
    // Without Accepted, a task that already ended (refused, failed, outcome
    // unknown, killed) reports that saved outcome; only a live task says
    // `starting`.
    Some(crate::commands::bash_orchestrate::runon_uncaptured_reply(
        registry, task_id, session, response,
    ))
}

fn accepted_runon_launch_reply(
    progress: Option<crate::bash_background::registry::remote::RemoteProgress>,
    response: &Response,
) -> Response {
    let mut reply = copy_response(response);
    let admission_note = reply.data["remote_admission_note"]
        .as_str()
        .map(str::to_owned);
    if let Some(data) = reply.data.as_object_mut() {
        data.remove("remote_admission_note");
        data.remove("remote_phase_note");
    }
    reply.data["status"] = json!("running");
    if let Some(progress) = progress {
        let phase = progress.phase.tag();
        reply.data["phase"] = json!(phase);
        reply.data["remote_phase"] = json!(phase);
        reply.data["remote_job_id"] = progress
            .job_id
            .map(|job_id| json!(job_id.to_string()))
            .unwrap_or(Value::Null);
    }
    let output_field =
        if reply.data.get("output").is_none() && reply.data.get("output_preview").is_some() {
            "output_preview"
        } else {
            "output"
        };
    if let Some(output) = reply.data[output_field].as_str() {
        let mut output = output.to_owned();
        for warning in [
            REMOTE_INPUT_CAPTURE_WARNING,
            REMOTE_INPUTS_COPIED_NOTE,
            admission_note.as_deref().unwrap_or(""),
            REMOTE_ADMISSION_PENDING_NOTE,
        ] {
            if let Some(prefix) = output.strip_suffix(warning) {
                output = prefix.trim_end_matches('\n').to_owned();
            }
        }
        reply.data[output_field] = json!(output);
    }
    reply
}

/// A deadline cannot wait for the blocking pool or task/artifact locks. Remote
/// commits publish this small in-memory projection before releasing task state,
/// so a delayed read never turns a saved Accepted or refusal into `starting`.
fn cached_runon_launch_reply(
    registry: &crate::bash_background::BgTaskRegistry,
    task_id: &str,
    session: &str,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    let mut inputs_copied = false;
    if let Some(launch) = registry.runon_launch_state(task_id, session) {
        inputs_copied = launch.inputs_copied;
        if let Some(terminal) = launch.terminal {
            let now = Instant::now();
            if let crate::commands::bash_orchestrate::BashStep::Done(reply) =
                crate::commands::bash_orchestrate::decide_bash_step(
                    terminal,
                    now,
                    false,
                    false,
                    now,
                    &response.id,
                )
            {
                return Some(reply);
            }
        }
        if launch.accepted {
            return background_runon.then(|| {
                crate::commands::bash_orchestrate::with_waiting_line(
                    accepted_runon_launch_reply(Some(launch.progress), response),
                    launch.admission_note,
                )
            });
        }
        if let Some(note) = launch.admission_note {
            let mut reply = copy_response(response);
            reply.data["remote_admission_note"] = json!(note);
            return Some(with_input_advice(&reply, inputs_copied));
        }
    }
    Some(with_input_advice(response, inputs_copied))
}

/// The launch reply when a deadline or module drain ends the capture wait.
/// Read the published launch state without waiting for task locks or the
/// blocking pool: accepted foreground calls keep their normal wait path,
/// accepted background calls get a refreshed task handle, and saved refusals
/// remain errors.
async fn unsettled_runon_launch_reply(
    registry: crate::bash_background::BgTaskRegistry,
    task_id: String,
    session: String,
    response: &Response,
    background_runon: bool,
) -> Option<Response> {
    cached_runon_launch_reply(&registry, &task_id, &session, response, background_runon)
}

/// The least time one capture-state read gets, even when the capture deadline
/// has already passed before the read starts (a slow dispatch can use up the
/// whole budget). Without it the first read after a late start always lost the
/// race against an expired deadline and answered with the capture warning for
/// a job the runner had already accepted. A read still stuck after this long
/// is treated as unreadable.
const RUNON_CAPTURE_READ_GRACE: Duration = Duration::from_secs(1);

/// Added to the promotion reply of a foreground `runon` call whose window
/// closed before the runner accepted the job.
pub(super) const REMOTE_ADMISSION_PENDING_NOTE: &str = "The remote job is queued for remote admission: the runner has not accepted it yet. It was not killed and keeps going, and its completion arrives on this task, so do not rerun the command.";

/// The reply for a runon task handed to the background before the runner has
/// accepted it. Foreground calls reach this at the end of their wait window;
/// explicit background calls reach it as soon as the task is registered and
/// keep background launch wording rather than claiming a foreground wait. Both
/// show the latest admission progress, or the admission-pending note if none
/// arrived. Every other reply passes through unchanged:
/// a finished or refused task, an accepted job, or a reply returned early because
/// AFT is restarting.
fn foreground_runon_reply(
    response: Response,
    window_end: Option<Instant>,
    background_runon: bool,
    cancel: &BashWaitCancel,
    timeout: Option<u64>,
    window_ms: u64,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> (Response, bool) {
    if (!background_runon && window_end.is_none_or(|end| Instant::now() < end))
        || cancel.drain.is_active()
        || !response.success
        || response.data["status"] != "starting"
    {
        return (response, false);
    }
    let Some(task_id) = response.data["task_id"].as_str() else {
        return (response, false);
    };
    let guidance = if background_runon {
        crate::commands::bash_orchestrate::format_background_launch(
            task_id,
            false,
            worker_session,
            bash_watch_available,
            hints,
        )
    } else {
        crate::commands::bash_orchestrate::format_promotion_message(
            task_id,
            timeout,
            window_ms,
            worker_session,
            bash_watch_available,
            hints,
        )
    };
    let admission_note = response.data["remote_admission_note"]
        .as_str()
        .unwrap_or(REMOTE_ADMISSION_PENDING_NOTE);
    let reply = Response::success(
        &response.id,
        json!({
            "output": format!("{guidance}\n{admission_note}"),
            "remote_admission_note": response.data["remote_admission_note"],
            "task_id": task_id,
            "status": "starting",
            "remote_phase": crate::bash_background::registry::remote::RemotePhase::Submitting.tag(),
            "remote_job_id": Value::Null,
        }),
    );
    let inputs_copied = response.data["output"]
        .as_str()
        .is_some_and(|output| output.ends_with(REMOTE_INPUTS_COPIED_NOTE));
    (with_input_advice(&reply, inputs_copied), !background_runon)
}

#[allow(clippy::too_many_arguments)]
async fn await_runon_launch_reply(
    registry: crate::bash_background::BgTaskRegistry,
    session: &str,
    response: &Response,
    deadline: Option<Instant>,
    cancel: &BashWaitCancel,
    claim: &drain::BashCallClaim,
    server_completion: bool,
    reply_deadline: Option<Instant>,
    background_runon: bool,
    reply_budget: crate::blocking_wait::ReplyBudget,
) -> Option<Response> {
    let deadline = deadline?;
    let task_id = response.data.get("task_id")?.as_str()?.to_owned();
    let capture = async {
        if background_runon {
            return cached_runon_launch_reply(&registry, &task_id, session, response, true);
        }
        loop {
            let observed_registry = registry.clone();
            let observed_task = task_id.clone();
            let observed_session = session.to_owned();
            let launch = copy_response(response);
            // Task-state and artifact access can block on disk or mutexes. Keep it
            // off the frame runtime and release every lock before polling again.
            // Wait for the worker to settle before reading a terminal state, so a
            // refusal is rendered from what the worker finished recording.
            let observation = tokio::task::spawn_blocking(move || {
                (observed_registry.runon_launch_pending(&observed_task, &observed_session)
                    != Some(true))
                .then(|| {
                    settled_runon_launch_reply(
                        &observed_registry,
                        &observed_task,
                        &observed_session,
                        &launch,
                        background_runon,
                    )
                })
            });
            let read_deadline = if background_runon {
                reply_budget.now() + Duration::from_millis(100)
            } else {
                deadline.max(reply_budget.now() + RUNON_CAPTURE_READ_GRACE)
            };
            match reply_budget.timeout_at(read_deadline, observation).await {
                Ok(Ok(Some(reply))) => return reply,
                Ok(Ok(None)) if background_runon => {
                    return Some(with_capture_warning(response));
                }
                Ok(Ok(None)) if reply_budget.now() < deadline => {
                    // tool-provider CONTRACT.md §4.4: a completed pending-state
                    // read proves the local supervisor of the remote job is live.
                    if let Some(progress) = &cancel.keepalive {
                        progress.report();
                    }
                    reply_budget
                        .sleep_until((reply_budget.now() + Duration::from_millis(20)).min(deadline))
                        .await;
                }
                // The state read itself overran the deadline and its grace;
                // reading it again could block the reply just as long.
                Err(_) => {
                    return cached_runon_launch_reply(
                        &registry,
                        &task_id,
                        session,
                        response,
                        background_runon,
                    )
                }
                _ => {
                    return unsettled_runon_launch_reply(
                        registry.clone(),
                        task_id.clone(),
                        session.to_owned(),
                        response,
                        background_runon,
                    )
                    .await;
                }
            }
        }
    };
    tokio::select! {
        biased;
        _ = claim.module_loop_claimed() => None,
        _ = cancel.cancelled() => None,
        _ = async { reply_budget.sleep_until(reply_deadline.unwrap()).await }, if reply_deadline.is_some() => cached_runon_launch_reply(&registry, &task_id, session, response, background_runon),
        _ = async {
            while !cancel.drain.is_active() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }, if !server_completion => unsettled_runon_launch_reply(
            registry.clone(),
            task_id.clone(),
            session.to_owned(),
            response,
            background_runon,
        )
        .await,
        reply = capture => reply,
    }
}

fn finish_bash_spawn_immediate(
    response: Response,
    ctx: &AppContext,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
    text_tx: &mut Option<oneshot::Sender<String>>,
    control_tx: &mut Option<oneshot::Sender<BashSpawnControl>>,
    allow_bg_completions: bool,
    repeat: &mut Option<crate::run_tool_call::RepeatObservation>,
) -> Response {
    let result = finalized_bash_result(
        response,
        ctx,
        session_id,
        format_context,
        allow_bg_completions,
        repeat.take(),
    );
    let ToolCallResult { text, response } = result;
    if let Some(tx) = text_tx.take() {
        let _ = tx.send(text);
    }
    if let Some(tx) = control_tx.take() {
        let _ = tx.send(BashSpawnControl::Immediate);
    }
    response
}

/// Preserve the unavailable refusal for worker programs and run routes that
/// cannot receive held replies. Capable agent programs use Cingulate instead.
fn refuse_run_permission_ask(response: Response, unavailable: bool) -> Response {
    if !unavailable
        || response.success
        || response.data.get("code").and_then(Value::as_str)
            != Some(crate::protocol::ERROR_PERMISSION_REQUIRED)
    {
        return response;
    }
    let mut asks = response.data.get("asks").cloned().unwrap_or(Value::Null);
    // Only a plugin that compares rules with the text of a line uses these fields.
    for ask in asks.as_array_mut().into_iter().flatten() {
        if let Some(ask) = ask.as_object_mut() {
            ask.remove("directories");
            ask.remove("savable_directories");
        }
    }
    Response::error_with_data(
        &response.id,
        crate::access_policy::PERMISSION_ASK_UNAVAILABLE,
        "this shell command needs permission, and a codemode program can't ask for it",
        json!({
            "permission": "bash",
            "resource": asks,
        }),
    )
}

#[cfg(test)]
mod run_permission_tests {
    use super::*;

    fn permission_required() -> Response {
        Response::error_with_data(
            "run-shell",
            crate::protocol::ERROR_PERMISSION_REQUIRED,
            "bash command requires permission",
            json!({"asks": [{
                "kind": "bash",
                "patterns": ["make"],
                "directories": ["/srv/a"],
                "savable_directories": ["/srv/a"],
            }]}),
        )
    }

    #[test]
    fn run_shell_permission_ask_is_refused_permission_ask_unavailable() {
        let refused = refuse_run_permission_ask(permission_required(), true);
        assert!(!refused.success);
        assert_eq!(refused.data["code"], "permission_ask_unavailable");
        assert_eq!(refused.data["permission"], "bash");
        assert_eq!(
            refused.data["resource"],
            json!([{"kind": "bash", "patterns": ["make"]}])
        );
        // The head's direct call keeps its ordinary approval request.
        let direct = refuse_run_permission_ask(permission_required(), false);
        assert_eq!(
            direct.data["code"],
            crate::protocol::ERROR_PERMISSION_REQUIRED
        );
    }
}

const BASH_STARTUP_MAX_MS: u64 = 20_000;

#[allow(clippy::too_many_arguments)]
fn submit_admitted_bash(
    handles_progress: bool,
    executor: &Arc<Executor>,
    completion_tx: &mpsc::Sender<BashDeferredCompletion>,
    poll_touch_tx: &mpsc::Sender<ProjectRootId>,
    metrics: &Arc<DispatchPathMetrics>,
    dispatch: DispatchFn,
    root: ProjectRootId,
    project_root: PathBuf,
    session_id: String,
    request_id: String,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    arguments: Value,
    mut format_context: crate::subc_format::FormatContext,
    cancel: BashWaitCancel,
    bind_trust: BindTrust,
    spawn_principal: crate::sandbox_spawn::AuthenticatedPrincipal,
    edit_slot_survives: Option<bool>,
    call_key: Option<String>,
    schema_pin: Option<String>,
    permissions_granted: Option<Vec<String>>,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
    worker_session: bool,
    worker_preset: bool,
    worker_jail: bool,
    server_completion: bool,
    remote_source: super::remote_policy::RemoteSource,
    reply_budget: crate::blocking_wait::ReplyBudget,
    startup_started_at: Instant,
    spawn_ctx: Arc<AppContext>,
    retry: Option<(Arc<drain::BashCallClaim>, JobCancellation)>,
    #[cfg(any(test, all(unix, feature = "test-hooks")))] timing_for_test: Option<
        Arc<BashTimingForTest>,
    >,
) {
    let received_at = reply_budget.received_at;
    #[cfg(any(test, all(unix, feature = "test-hooks")))]
    let spawn_timing_for_test = timing_for_test.clone();
    let run_scope = cancel.run_scope.clone();
    let scope_stamp = cancel.scope.clone();
    let managed_chat = super::route_bind::is_managed_chat_scope(scope_stamp.as_ref());
    let speech_seed = cancel.speech_seed.clone();
    let secret_identity = super::secret_consent::current_identity();
    let display_tx = harness_display::forward(
        secret_identity.as_ref(),
        &spawn_ctx,
        completion_tx,
        &arguments,
    );
    let completion_tx = display_tx.as_ref().unwrap_or(completion_tx);
    let log_issuer = secret_identity
        .as_ref()
        .map(|identity| identity.harness.clone())
        .or_else(|| match &spawn_principal {
            crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { harness, .. } => {
                Some(harness.clone())
            }
            crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty => None,
        });
    let allow_bg_completions = secret_identity
        .as_ref()
        .is_none_or(|identity| identity.allows_inline_bg_completions());
    let program_held = secret_identity.as_ref().is_some_and(running_hold_route);
    let saved_output_route = secret_identity
        .as_ref()
        .and_then(|identity| identity.saved_output_route());
    let task_identity = secret_identity
        .as_ref()
        .and_then(|identity| identity.run_owner.as_ref())
        .and_then(|owner| owner.task_identity.clone())
        .or_else(|| crate::bash_background::TaskIdentity::from_principal(&spawn_principal));
    let wait_limit_caller = WaitLimitCaller::new(
        worker_session,
        secret_identity.as_ref().map_or_else(
            || {
                task_identity
                    .as_ref()
                    .is_some_and(super::runner_notices::is_runner)
            },
            super::runner_notices::runner_route,
        ),
    );
    let program_call = secret_identity
        .as_ref()
        .is_some_and(|identity| identity.run_owner.is_some());
    // The scope of the route a codemode call acts for: the head agent's for an
    // agent run, the worker's own for a worker run. A background command the
    // program starts is recorded under it (see `task_scope` below).
    let program_owner_scope = secret_identity
        .as_ref()
        .and_then(|identity| identity.run_owner.as_ref())
        .and_then(|owner| owner.owner_route.scope.clone());
    let program_approval = program_call
        && permissions_granted
            .as_ref()
            .is_some_and(|permissions| !permissions.is_empty());
    let secret_scopes = secret_identity
        .as_ref()
        .map(super::secret_consent::call_scopes);
    let run_scoped = run_scope.is_some();
    // Local startup must answer early enough for its reply to be queued and
    // relayed before the client's deadline. OpenCode and Pi extend their reply
    // deadlines for runon calls to allow input capture after task registration.
    let grant_scope = crate::access_policy::current_scope();
    let grant_denial = crate::access_policy::scope_grants_denial();
    let ask_route = crate::access_policy::current_ask_route();
    let follows_approval =
        program_approval::follows_approval(permissions_granted.as_deref(), &ask_route);
    let ask_unavailable =
        run_scoped && matches!(ask_route, crate::access_policy::AskRoute::Unavailable);
    let shell_permission_responder = matches!(
        ask_route,
        crate::access_policy::AskRoute::Plugin { .. }
            | crate::access_policy::AskRoute::Elicitation { .. }
    );
    let no_shell_permission_responder = !program_call
        && !shell_permission_responder
        && secret_identity
            .as_ref()
            .is_some_and(|identity| identity.reply_policy().model_only);
    // Reuse the admitted context so formatting a hint cannot wait on the scheduler lock.
    let offers = |tool| {
        format_context.reply_availability.as_ref().map_or_else(
            || {
                secret_identity.as_ref().is_none_or(|identity| {
                    crate::tool_gate::catalog_keeps(tool, &identity.disabled_tools)
                })
            },
            |availability| availability.offers(tool),
        )
    };
    let search_registered = server_completion || spawn_ctx.config().aft_search_registered;
    format_context.bash_code_search_hint = arguments
        .get("command")
        .and_then(Value::as_str)
        .filter(|_| {
            arguments.get("background").and_then(Value::as_bool) != Some(true)
                && arguments.get("pty").and_then(Value::as_bool) != Some(true)
        })
        .map(|command| {
            crate::subc_format::BashCodeSearchHint::new(
                command.into(),
                arguments
                    .get("workdir")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                (search_registered && offers("search")).then(|| {
                    if worker_preset || server_completion {
                        "search"
                    } else {
                        "aft_search"
                    }
                    .into()
                }),
                offers("grep").then(|| "grep".into()),
                format_context
                    .host_tool_names
                    .as_ref()
                    .map_or("bash", |names| names.shell())
                    .into(),
                format_context.runner_notice.clone(),
            )
        });
    let server_completion = server_completion || run_scoped;
    if matches!(ask_route, crate::access_policy::AskRoute::Plugin { .. }) {
        spawn_ctx.mark_standalone_plugin_host();
    }
    // Capture unavailable grants on the executor, where database reads belong,
    // and annotate only the reply being delivered, not each foreground poll.
    let notice_snapshot = Arc::new(parking_lot::Mutex::new(Vec::new()));
    let snapshot_for_reply = notice_snapshot.clone();
    let notice_state = spawn_ctx.launch_grant_state.clone();
    let notice_key = match &ask_route {
        crate::access_policy::AskRoute::Consent { launch, .. } => launch.clone(),
        _ => None,
    };
    let annotated_completion_tx = notice_key.map(|key| {
        let (tx, mut annotated_completion_rx) = mpsc::channel::<BashDeferredCompletion>(1);
        let completion_forward = completion_tx.clone();
        let completion_metrics = metrics.clone();
        tokio::spawn(async move {
            while let Some(mut done) = annotated_completion_rx.recv().await {
                decrement_counted_channel(&completion_metrics.bash_deferred_queued);
                if let Some(result) = done.result.as_mut() {
                    let notices = notice_state.notices(&key, &snapshot_for_reply.lock());
                    crate::context::launch_grants::annotate_shell_reply(
                        &mut result.text,
                        &mut result.response,
                        &notices,
                    );
                }
                let _ = send_counted_channel(
                    &completion_forward,
                    &completion_metrics.bash_deferred_queued,
                    done,
                )
                .await;
            }
        });
        tx
    });
    let completion_tx = annotated_completion_tx.as_ref().unwrap_or(completion_tx);
    let raw_args = arguments
        .get("params")
        .filter(|params| params.is_object())
        .unwrap_or(&arguments);
    let awaited = super::awaited_work::Candidate::for_call(
        program_owner_scope.as_ref().or(scope_stamp.as_ref()),
        &session_id,
        raw_args,
    );
    let awaited_promotion = (!run_scoped)
        .then(|| AwaitedPromotion::for_call(scope_stamp.as_ref(), &session_id, raw_args))
        .flatten();
    let blocking_intent = ["wait", "block_to_completion"].iter().any(|key| {
        raw_args
            .get(*key)
            .and_then(crate::subc_translate::model_boolean)
            == Some(true)
    });
    // A PTY launch always hands back its task id so the caller can drive the
    // interactive command with bash_write/bash_status.
    // Other server-owned calls own their command until it ends, except a
    // `background` launch by a top-level (head) agent on a runner that hosts
    // heads, where completion reaches the session later as a notice. Handed-back
    // tasks are ordinary background tasks: a cancel or route close before
    // the reply hands them off instead of killing them, and a slow startup
    // hands back the task id.
    let hands_back_launch = server_completion
        && (raw_args
            .get("pty")
            .and_then(crate::subc_translate::model_boolean)
            == Some(true)
            || (!run_scoped
                && !worker_session
                && !worker_preset
                && !worker_jail
                && secret_identity.as_ref().is_some_and(|identity| {
                    identity.session == session_id && runner_head_route(identity)
                })
                && raw_args
                    .get("background")
                    .and_then(crate::subc_translate::model_boolean)
                    == Some(true)));
    let owns_command = server_completion && !hands_back_launch;
    let capture_wait_mode = raw_args
        .get("wait")
        .and_then(crate::subc_translate::model_boolean)
        == Some(true)
        && !server_completion;
    let worker_wait_max_ms = crate::commands::bash_orchestrate::worker_wait_max_ms(&spawn_ctx);
    let blocking_cap_ms = crate::commands::bash_orchestrate::blocking_wait_cap_ms(
        blocking_intent,
        worker_wait_max_ms,
    )
    .map(|cap| {
        cap.min(
            reply_budget
                .deadline
                .saturating_duration_since(received_at)
                .as_millis() as u64,
        )
    });
    let capture_deadline = raw_args
        .get("runon")
        .filter(|value| !value.is_null())
        .map(|_| {
            received_at
                + raw_args
                    .get("timeout")
                    .and_then(Value::as_u64)
                    .map(Duration::from_millis)
                    .unwrap_or(REMOTE_INPUT_CAPTURE_WAIT)
                    .min(REMOTE_INPUT_CAPTURE_WAIT)
                    .min(
                        blocking_cap_ms
                            .map(Duration::from_millis)
                            .unwrap_or(REMOTE_INPUT_CAPTURE_WAIT),
                    )
        });
    #[cfg(any(test, all(unix, feature = "test-hooks")))]
    let capture_deadline = capture_deadline.map(|deadline| {
        timing_for_test
            .as_ref()
            .and_then(|timing| timing.capture_wait)
            .map_or(deadline, |wait| received_at + wait)
    });
    let capture_deadline = capture_deadline.map(|deadline| reply_budget.cap(deadline));
    // The short foreground window belongs only to nonblocking calls. A blocking
    // call keeps the existing 15 s startup admission budget, then waits for a
    // committed command until its blocking cap, even if startup bookkeeping is slow.
    let startup_window = if server_completion {
        BASH_STARTUP_MAX_MS
    } else if blocking_intent {
        15_000.min(blocking_cap_ms.expect("blocking wait cap"))
    } else {
        crate::commands::bash_orchestrate::resolve_foreground_wait_window_ms(
            spawn_ctx.config().foreground_wait_window_ms,
        )
    }
    .min(BASH_STARTUP_MAX_MS);
    // A nonblocking foreground `runon` call answers within the same foreground
    // window as a local command, counted from when the call arrived, never
    // from when the runner accepts the job. The runner can take far longer than
    // the window to accept a job when it is busy, and the host plugins give an
    // ordinary foreground call only the window plus a short margin before they
    // give up. A caller that gives up gets no task id, cannot tell whether the
    // job ran, and may run it a second time. So the wait for the runner's
    // acceptance ends at the window, and a job still unaccepted by then is
    // handed to the background with its task id (`foreground_runon_reply`).
    let background_runon = capture_deadline.is_some()
        && raw_args
            .get("background")
            .and_then(crate::subc_translate::model_boolean)
            == Some(true);
    let foreground_runon = capture_deadline.is_some()
        && !blocking_intent
        && !server_completion
        && !["background", "pty"].iter().any(|key| {
            raw_args
                .get(*key)
                .and_then(crate::subc_translate::model_boolean)
                == Some(true)
        });
    let foreground_runon_deadline = foreground_runon
        .then(|| reply_budget.cap(received_at + Duration::from_millis(startup_window)));
    let capture_deadline = capture_deadline
        .map(|deadline| foreground_runon_deadline.map_or(deadline, |window| deadline.min(window)));
    // The capture wait's state reads get a short grace past the window (see
    // `RUNON_CAPTURE_READ_GRACE`); a read still blocked then must not hold a
    // foreground reply any longer.
    let capture_reply_deadline = foreground_runon_deadline
        .map_or(reply_budget.deadline, |window| {
            reply_budget.cap(window + RUNON_CAPTURE_READ_GRACE)
        });
    let foreground_runon_timeout = raw_args.get("timeout").and_then(Value::as_u64);
    let startup_deadline =
        reply_budget.cap(startup_started_at + Duration::from_millis(startup_window));
    let receipt = Arc::new(
        crate::bash_background::SpawnReceipt::new_with_start_time(
            startup_deadline,
            startup_started_at,
        )
        .with_reply_clock(reply_budget)
        .with_launch_reply(["background", "pty"].iter().any(|key| {
            raw_args
                .get(*key)
                .and_then(crate::subc_translate::model_boolean)
                == Some(true)
        }))
        .with_log_route(route.channel, route.epoch, corr)
        .with_earlier_step_calls(metrics.step_order.overtaken_calls(route, corr)),
    );
    metrics.record_bash_startup_timing(route, corr, &receipt);
    let changed_files_budget = (spawn_ctx.config().bash.changed_files
        != crate::config::BashChangedFiles::Off
        && (server_completion
            || !["background", "pty"].iter().any(|key| {
                raw_args
                    .get(*key)
                    .and_then(crate::subc_translate::model_boolean)
                    == Some(true)
            })))
    .then(|| crate::bash_changed_files::BudgetGuard::new(reply_budget.deadline));
    if let Some(budget) = &changed_files_budget {
        receipt.bind_changed_files_deadline(budget.shared());
    }
    // Bind before dispatch so even a command that exits inside spawn sees the
    // caller's deadline. Clear on the reply channel, including startup handoffs
    // whose executor job can still be finishing after the caller has its task id.
    let changed_files_completion_tx = changed_files_budget.map(|budget| {
        let (tx, mut rx) = mpsc::channel::<BashDeferredCompletion>(1);
        let forward = completion_tx.clone();
        let budget_metrics = metrics.clone();
        tokio::spawn(async move {
            while let Some(done) = rx.recv().await {
                decrement_counted_channel(&budget_metrics.bash_deferred_queued);
                budget.clear();
                let _ = send_counted_channel(&forward, &budget_metrics.bash_deferred_queued, done)
                    .await;
            }
        });
        tx
    });
    let completion_tx = changed_files_completion_tx
        .as_ref()
        .unwrap_or(completion_tx);
    let receipt_for_spawn = Arc::clone(&receipt);
    let admitted = Arc::new(AtomicBool::new(false));
    let admitted_for_spawn = Arc::clone(&admitted);
    let (claim, spawn_cancel) = retry.unwrap_or_else(|| {
        (
            metrics.held_bash_calls.insert(route, corr),
            JobCancellation::new(),
        )
    });
    // Approval resumes a program whose held first reply already ended the
    // original REQUEST (tool-provider CONTRACT.md §4.4).
    if let Some(progress) = cancel.keepalive.as_ref().filter(|_| !program_approval) {
        metrics
            .held_bash_calls
            .record_keepalive(route, corr, progress);
    }
    if handles_progress {
        metrics
            .held_bash_calls
            .record_progress(route, corr, &spawn_ctx, &request_id);
    }
    let (spawn_control_tx, spawn_control_rx) = oneshot::channel::<BashSpawnControl>();
    let (spawn_text_tx, spawn_text_rx) = oneshot::channel::<String>();
    let root_for_spawn = root.clone();
    let request_id_for_spawn = request_id.clone();
    let session_for_spawn = session_id.clone();
    let spawn_log_session = log_ctx::SessionContext::new(session_id.clone(), log_issuer.as_deref());
    let project_root_for_spawn = project_root.clone();
    // A runner head's rewritten `cat`/`head`/`tail` mints hashline tags like
    // its `read`, so it installs the binding its catalog's recorded edit mode
    // calls for (see `run_tool_call::resolve_head_edit_mode`). A worker's
    // bash call never reads a head catalog's mode.
    let head_catalog_key = super::secret_consent::current_identity()
        .filter(|identity| !worker_session && identity.session == session_id)
        .and_then(|identity| super::tool_provider::head_catalog_key(&identity));
    let format_context_for_spawn = format_context.clone();
    // A call that returns its result ends in exactly one of three places: the
    // spawn job answers it at once (a rewritten command, an error, or a
    // background launch), a poll job answers it when the foreground wait
    // finishes, or the promote job answers it when the wait window closes. Each
    // gets its own copy; only the one that answers observes the call. A held
    // call the module loop answers instead (drain or cancel) carries no result
    // and is not observed.
    let mut repeat_for_spawn = repeat.clone();
    let ledger_carrier = cancel
        .ledger_carrier
        .clone()
        .unwrap_or_else(|| super::tool_provider::ledger_carrier(&spawn_principal));
    let ledger_key =
        call_key
            .as_ref()
            .filter(|_| server_completion)
            .map(|key| crate::db::call_ledger::Key {
                carrier: ledger_carrier.clone(),
                call_key: key.clone(),
            });
    // A task records the same requester as its call's ledger row.
    let task_requester = cancel.ledger_carrier.clone();
    let submit_executor = executor.clone();
    if let Some(session) = super::stop_session::key_for_principal(&spawn_principal) {
        metrics.held_bash_calls.record_startup(
            route,
            corr,
            drain::BashStartup {
                session,
                root: root.clone(),
                receipt: Some(receipt.clone()),
                cancel: spawn_cancel.clone(),
            },
        );
    }
    let submit_cancel = spawn_cancel.clone();
    let escape_cancel = (super::consent::sandbox_escape::argument(&arguments).is_some()
        && secret_identity
            .as_ref()
            .is_some_and(|identity| super::consent::sandbox_escape::active(&spawn_ctx, identity)))
    .then(|| cancel.clone());
    let permissions_granted = permissions_granted.filter(|granted| {
        !granted.is_empty()
            || program_call
            || escape_cancel.is_some()
            || matches!(bind_trust, BindTrust::Untrusted)
            || !program_approval::waits_only_for_returned_files(&arguments)
    });
    let submit_request_id = request_id.clone();
    let awaited_for_spawn = awaited.clone();
    let identity_for_reply = task_identity.clone();
    let step_order = Arc::clone(&metrics.step_order);
    let step_background_shell = super::step_order::shell_starts_in_background(raw_args);
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let (door_ctx, door_cancel, door_metrics) =
        (spawn_ctx.clone(), cancel.clone(), metrics.clone());
    // Even submission can wait for a scheduler lock. The reply timer below
    // lives on the frame runtime; submission and every spawn syscall do not.
    let spawn_submission = tokio::task::spawn_blocking(move || {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let door = program_door::Admission::discover(
            &door_ctx,
            secret_identity.as_ref(),
            &bind_trust,
            worker_session || worker_jail,
            &arguments,
            &door_cancel,
            &door_metrics,
        );
        let _availability = format_context_for_spawn.enter_reply_availability();
        submit_executor.submit_tool_call_with_cancellation_async(
            root_for_spawn,
            Lane::Mutating,
            submit_request_id,
            "bash",
            Box::new(move |ctx| {
                let _task_identity = crate::bash_background::task_identity_scope(
                    task_identity,
                );
                let _saved_outputs = crate::saved_outputs::enter(saved_output_route);
                let _progress = crate::context::progress_origin_guard(
                    &request_id_for_spawn, route.channel, route.epoch, corr,
                );
                log_ctx::with_context(Some(spawn_log_session), || {
                    admitted_for_spawn.store(true, Ordering::Relaxed);
                    receipt_for_spawn.enter_startup_step(
                        crate::bash_background::BashStartupStep::Setup,
                    );
                    if receipt_for_spawn.refused() {
                        return Response::error(
                            &request_id_for_spawn,
                            "bash_start_deadline",
                            "bash startup deadline expired while queued for executor admission",
                        );
                    }
                    let mut spawn_text_tx = Some(spawn_text_tx);
                    let mut spawn_control_tx = Some(spawn_control_tx);

                    if matches!(bind_trust, BindTrust::Untrusted) && permissions_granted.is_none() {
                        let response = bash_denied_untrusted_response(request_id_for_spawn.clone());
                        return finish_bash_spawn_immediate(
                            response,
                            ctx,
                            &session_for_spawn,
                            &format_context_for_spawn,
                            &mut spawn_text_tx,
                            &mut spawn_control_tx,
                            false,
                            &mut repeat_for_spawn,
                        );
                    }

                    // Native bash skips the normal tool-call registration flow, so update the
                    // registration before rewriting. Rewritten reads then match ordinary reads.
                    if edit_slot_survives.is_some() {
                        crate::run_tool_call::ensure_hashline_registration(
                            ctx,
                            &project_root_for_spawn,
                            &session_for_spawn,
                            edit_slot_survives,
                            false,
                        );
                    }
                    if let Some(key) = &head_catalog_key {
                        crate::run_tool_call::resolve_head_edit_mode(
                            ctx,
                            &project_root_for_spawn,
                            &session_for_spawn,
                            key,
                        );
                    }

                    let mut translated = match crate::subc_translate::subc_translate_owned(
                        "bash",
                        arguments,
                        &project_root_for_spawn,
                    ) {
                        Ok(translated) => translated,
                        Err(error) => {
                            let response = Response::error(
                                request_id_for_spawn.clone(),
                                error.code,
                                error.message,
                            );
                            return finish_bash_spawn_immediate(
                                response,
                                ctx,
                                &session_for_spawn,
                                &format_context_for_spawn,
                                &mut spawn_text_tx,
                                &mut spawn_control_tx,
                                allow_bg_completions,
                                &mut repeat_for_spawn,
                            );
                        }
                    };
                    // A worker's sandbox escape honors `bash_permissions`, and the
                    // consent layer asks the person its shell questions through
                    // Cingulate, so it never counts as a call without a responder.
                    let worker_escape = worker_jail && escape_cancel.is_some();
                    let no_shell_permission_responder = no_shell_permission_responder && !worker_escape;
                    if let Some(grants) = permissions_granted {
                        // Programs and worker escapes honor `bash_permissions`.
                        // Every head keeps the scanner, including a head whose
                        // route has nobody to answer shell questions: its
                        // outside-project and host deny rules still apply.
                        #[cfg(unix)]
                        let input = translated.args.get("command").and_then(Value::as_str)
                            .is_some_and(aft_engine::local_secret::password_approval::is_input_command);
                        #[cfg(not(unix))]
                        let input = false;
                        if (!program_call && !worker_escape && !input) || matches!(bind_trust, BindTrust::Untrusted) {
                            translated.args.insert("permissions_requested".to_string(), Value::Bool(true));
                        }
                        let head = !program_call
                            && !worker_escape
                            && !no_shell_permission_responder
                            && matches!(bind_trust, BindTrust::FirstParty);
                        let grants = program_approval::rerun_grants(grants, &translated.args, head);
                        translated.args.insert("permissions_granted".to_string(), Value::Array(grants.into_iter().map(Value::String).collect()));
                    } else if no_shell_permission_responder {
                        translated.args.remove("permissions_granted");
                    }
                    // `worker_session` comes from the plugin-set field of the subc
                    // call body, never from the agent's arguments: an agent must not be able to claim it is a
                    // worker to lift the default hard kill on its command.
                    translated
                        .args
                        .remove(crate::protocol::WORKER_SESSION_FIELD);
                    if worker_session {
                        translated.args.insert(
                            crate::protocol::WORKER_SESSION_FIELD.to_string(),
                            Value::Bool(true),
                        );
                    }
                    // Likewise the caller's tool names, taken from the call body
                    // (kept on the call's format context), never from the arguments.
                    translated
                        .args
                        .remove(crate::host_tool_names::HOST_TOOL_NAMES_FIELD);
                    if let Some(names) = &format_context_for_spawn.host_tool_names {
                        translated.args.insert(
                            crate::host_tool_names::HOST_TOOL_NAMES_FIELD.to_string(),
                            serde_json::json!(names),
                        );
                    }
                    if let Some(scope) = &run_scope {
                        if let Err(error) = scope.cached_budget().and_then(|budget| budget.constrain_bash(&mut translated.args)) {
                            return finish_bash_spawn_immediate(
                                Response::error(&request_id_for_spawn, &error.code, error.message),
                                ctx, &session_for_spawn, &format_context_for_spawn,
                                &mut spawn_text_tx, &mut spawn_control_tx, allow_bg_completions, &mut repeat_for_spawn,
                            );
                        }
                    }
                    let settings = bash_settings_from_translated(&translated.args);
                    // A program can exit after launching a background command.
                    // That command follows the owner's scope; a foreground
                    // command follows the run that waits for it.
                    let task_scope = match &program_owner_scope {
                        Some(owner_scope) if settings.background => Some(owner_scope.clone()),
                        _ => scope_stamp.clone(),
                    };
                    let runon_requested = translated.args.contains_key("runon");
                    let raw_req = RawRequest { id: request_id_for_spawn.clone(),
                    command: "bash".to_string(),
                    lsp_hints: None,
                    session_id: Some(session_for_spawn.clone()),
                    params: Value::Object(translated.args), };
                    if program_call {
                        if let Err(response) = super::tool_provider::check_program_scope(ctx, &request_id_for_spawn, secret_identity.as_ref().expect("program call has an authenticated identity")) {
                            return finish_bash_spawn_immediate(response, ctx, &session_for_spawn,
                                &format_context_for_spawn, &mut spawn_text_tx, &mut spawn_control_tx, allow_bg_completions, &mut repeat_for_spawn);
                        }
                    }
                    if let Some(key) = &ledger_key {
                        let begun = if program_approval {
                            super::tool_provider::begin_approved_call(ctx, key, &request_id_for_spawn, secret_identity.as_ref().expect("program approval has an authenticated identity"))
                        } else if let Some(identity) = secret_identity.as_ref().filter(|_| follows_approval) {
                            super::tool_provider::begin_answered_call(ctx, key, &request_id_for_spawn, identity)
                        } else {
                            Ok(())
                        };
                        if let Err(response) = begun {
                            return finish_bash_spawn_immediate(response, ctx, &session_for_spawn,
                                &format_context_for_spawn, &mut spawn_text_tx, &mut spawn_control_tx, allow_bg_completions, &mut repeat_for_spawn);
                        }
                    }
                    let _display = super::rich_ui::display::enter(ledger_key.as_ref());
                    let (response, storage_dir) =
                        crate::sandbox_spawn::with_authenticated_principal(spawn_principal, || {
                            let history_route = secret_identity.clone();
                            let history_admission = history_route.as_ref().map_or_else(
                                || ctx.admit_local_history(ctx.config().harness.as_ref()),
                                |identity| super::persistence::history::admit(ctx, &identity.harness),
                            );
                            let _settings_notes = secret_identity.as_ref().and_then(|identity| {
                                super::settings::record_settings_edits(ctx, identity, bind_trust)
                            });
                            let _awaited = awaited_for_spawn.as_ref().map(|item| item.prepare(ctx.bash_background()));
                            let _can_ask = super::consent::sandbox_escape::offered_scope(ctx, secret_identity.as_ref(), schema_pin.as_deref());
                            let _head_default = super::consent::sandbox_escape::head_launch_scope(ctx, secret_identity.as_ref(), worker_jail);
                            // Check restoration after both guards drop.
                            #[cfg(test)]
                            let _secret_restored = super::secret_consent::SecretContextRestoreCheck::new();
                            let _secret_identity = super::secret_consent::SecretIdentityGuard::install_optional(secret_identity);
                            let _secret_scopes = super::secret_consent::SecretScopeGuard::install(secret_scopes);
                            #[cfg(any(target_os = "linux", target_os = "macos"))]
                            let _program_door = aft_engine::local_secret::program_door::scope(
                                door.and_then(|door| door.bind(ctx, &project_root_for_spawn, &door_metrics)),
                            );
                            let _grant_scope = crate::access_policy::scope_guard(grant_scope);
                            let _grants = crate::access_policy::scope_grants_guard(grant_denial);
                            let _ask_route = crate::access_policy::ask_route_guard(Some(ask_route));
                            crate::sandbox_spawn::with_worker_jail(worker_jail, || {
                            crate::bash_background::with_call_key(call_key, || {
                                crate::bash_background::registry::with_ledger_spawn(
                                    ledger_key.clone(),
                                    || {
                                        (
                                            crate::bash_background::with_spawn_receipt(
                                                Arc::clone(&receipt_for_spawn),
                                                || {
                                                    crate::bash_background::with_worker_preset(
                                                        worker_preset,
                                                        || crate::bash_background::with_remote_policy(
                                                            super::remote_policy::lookup(
                                                                ctx,
                                                                &remote_source,
                                                            ),
                                                         || {
                                                              crate::bash_background::registry::with_scope_spawn(task_scope.clone(), || super::speech_startup::with_launch(speech_seed.clone(),&ctx.storage_dir(),Some(startup_deadline),|| {
                                                                  let run_dispatch = || {
                                                                      crate::bash_rewrite::with_rewrites_off(run_scoped, || {
                                                                           crate::bash_background::with_call_requester(task_requester, || {
                                                                               match ctx.unrestored_launch_grants(&raw_req.id) {
                                                                                    Ok(grants) => {
                                                                                        *notice_snapshot.lock() = grants;
                                                                                        if let Some(cancel) = &escape_cancel {
                                                                                            super::consent::sandbox_escape::dispatch_with_setting(dispatch, raw_req, ctx, &bind_trust, || {
                                                                                                !receipt_for_spawn.refused()
                                                                                                    && !cancel.connection.is_cancelled()
                                                                                                    && !cancel.route.is_cancelled()
                                                                                                    && !cancel.drain.is_active()
                                                                                            })
                                                                                        } else {
                                                                                            dispatch(raw_req, ctx)
                                                                                        }
                                                                                    }
                                                                                   Err(response) => response,
                                                                               }
                                                                           })
                                                                      })
                                                                  };
                                                                    let run_dispatch = || match history_route {
                                                                        Some(identity) => crate::bash_rewrite::dispatch::with_edit_route(
                                                                            move |request, ctx, execute| super::persistence::history::run(
                                                                                &identity, ctx, request.clone(),
                                                                                |request| {
                                                                                    let response = execute(&request);
                                                                                    ctx.backup().lock().finish_undo_steps();
                                                                                    response
                                                                                },
                                                                                |refusal| refusal,
                                                                            ), run_dispatch,
                                                                        ),
                                                                        None => run_dispatch(),
                                                                    };
                                                                    let run_dispatch = || crate::bash_permissions::with_no_shell_permission_responder(no_shell_permission_responder, run_dispatch);
                                                                    let run_dispatch = || crate::backup::boundary::with_history_admission(history_admission, run_dispatch);
                                                                    let run_dispatch = || aft_engine::agent_child_env::managed_chat::with_route(managed_chat, run_dispatch);
                                                                   #[cfg(not(any(test, all(unix, feature = "test-hooks"))))]
                                                                   let response = crate::bash_background::with_schema_pin(schema_pin, run_dispatch);
                                                                   #[cfg(any(test, all(unix, feature = "test-hooks")))]
                                                                   let response = with_bash_timing_for_test(spawn_timing_for_test.clone(), || crate::bash_background::with_schema_pin(schema_pin, run_dispatch));
                                                                   let response = refuse_run_permission_ask(response, ask_unavailable);
                                                                   if runon_requested {
                                                                       log_runon_refusal(route, &session_for_spawn, &response);
                                                                   }
                                                                  // Registration and revocation can race across actors.
                                                                  // Recheck after dispatch so neither ordering loses the task.
                                                                  if let Some(scope) = &task_scope {
                                                                      ctx.bash_background().kill_scope_if_revoked(scope);
                                                                  }
                                                                  response
                                                              }))
                                                         },
                                                        ),
                                                    )
                                                },
                                            ),
                                            crate::bash_background::task_storage_dir(ctx),
                                        )
                                    },
                                )
                            })
                            })
                        });
                     if response.success {
                         super::remote_policy::note_use(ctx, remote_source);
                     }
                     if let Some(task_id) = response.data["task_id"].as_str().filter(|_| response.success) {
                         if step_order.tracks_shell_end(route, corr) {
                             if let Some(completion) = ctx.bash_background().command_end(task_id, &session_for_spawn) {
                                 step_order.shell_completion(route, corr, completion);
                             }
                         }
                         step_order.shell_started(route, corr, step_background_shell, task_id);
                     }
                    super::tool_provider::note_native_outcome(ctx, ledger_key.as_ref(), &response, follows_approval);
                    if !response.success {
                        return finish_bash_spawn_immediate(
                            response,
                            ctx,
                            &session_for_spawn,
                            &format_context_for_spawn,
                            &mut spawn_text_tx,
                            &mut spawn_control_tx,
                            allow_bg_completions,
                            &mut repeat_for_spawn,
                        );
                    }

                    let Some(task_id) = response
                        .data
                        .get("task_id")
                        .and_then(Value::as_str)
                        .map(str::to_string)
                    else {
                        return finish_bash_spawn_immediate(
                            response,
                            ctx,
                            &session_for_spawn,
                            &format_context_for_spawn,
                            &mut spawn_text_tx,
                            &mut spawn_control_tx,
                            allow_bg_completions,
                            &mut repeat_for_spawn,
                        );
                    };
                    let mode = response
                        .data
                        .get("mode")
                        .and_then(Value::as_str)
                        .unwrap_or("pipes");
                    let is_pty = mode == "pty" || settings.pty;
                    // A codemode program's background launch answers at once like
                    // a classic one; its task belongs to the program's owner
                    // (see `task_scope`), not to the run.
                    let launch_answers_now = !server_completion
                        || (run_scoped && settings.background)
                        || hands_back_launch;
                    if launch_answers_now && (is_pty || settings.background) {
                        // A terminal spawn reply still has no display text;
                        // format the launch guidance before answering the host.
                        let mut launch_response = bash_background_launch_response(
                            &request_id_for_spawn,
                            &task_id,
                            is_pty,
                            worker_session,
                            format_context_for_spawn
                                .bash_watch_available
                                .unwrap_or(worker_session),
                            format_context_for_spawn.bash_hint_names,
                            &crate::commands::bash_orchestrate::kill_deadline_note(
                                ctx.bash_background(),
                                &task_id,
                                &session_for_spawn,
                                worker_session,
                            ),
                        );
                        launch_response.data["status"] = response.data["status"].clone();
                        return finish_bash_spawn_immediate(
                            launch_response,
                            ctx,
                            &session_for_spawn,
                            &format_context_for_spawn,
                            &mut spawn_text_tx,
                            &mut spawn_control_tx,
                            allow_bg_completions,
                            &mut repeat_for_spawn,
                        );
                    }

                    // The blocking wait cap limits every caller's reply wait,
                    // regardless of the route's cancellation policy. Reaching
                    // that cap hands back a task id without killing the command;
                    // the command's own timeout still governs its lifetime.
                    let worker_cap_ms = if run_scoped { None } else { blocking_cap_ms };
                    let wait_window_ms = worker_cap_ms.unwrap_or_else(|| {
                        crate::commands::bash_orchestrate::select_foreground_wait_window_ms(
                            ctx.config().foreground_wait_window_ms,
                            settings.timeout,
                            settings.wait,
                        )
                    });
                    let wait_window_ms =
                        if settings.wait || settings.block_to_completion || server_completion {
                            wait_window_ms
                        } else {
                            // Shorten only the execution wait in promotion probes;
                            // the generic foreground override also fences startup.
                            #[cfg(any(test, feature = "test-timing-hooks"))]
                            let wait_window_ms =
                                std::env::var("AFT_TEST_SUBC_BASH_PROMOTION_WAIT_MS")
                                    .ok()
                                    .and_then(|value| value.parse::<u64>().ok())
                                    .unwrap_or(wait_window_ms);
                            wait_window_ms.min(20_000)
                        };
                    let deadline = reply_budget.cap(received_at + Duration::from_millis(wait_window_ms));
                    receipt_for_spawn.limit_changed_files_deadline(deadline);
                    // Server-owned calls use the outer transport timer rather
                    // than this ordinary remote-job handback timer.
                    let remote_handback = ((settings.block_to_completion || settings.wait)
                        && !server_completion)
                        .then(|| {
                            let waited_ms =
                                crate::commands::bash_orchestrate::remote_block_handback_ms(
                                    settings.timeout,
                                    worker_cap_ms,
                                );
                            (reply_budget.cap(received_at + Duration::from_millis(waited_ms)), waited_ms)
                        });
                    let project_root = ctx.config().project_root.clone();
                    // Register the session as detachable exactly like the
                    // standalone path (bash_orchestrate) does: without this, a
                    // bash_wait_detach signal finds no active wait and wait:true
                    // blocks through user messages.
                    let detach_on_user_message = settings.wait && !server_completion;
                    ctx.bash_background()
                        .register_foreground_task(&session_for_spawn, &task_id);
                    if detach_on_user_message {
                        ctx.bash_background()
                            .begin_wait_mode_session(&session_for_spawn, &task_id);
                    }
                    // The watchdog can beat a queued poll or promotion. Prepare
                    // the same blocking-wait guidance while task state is still
                    // available, rather than reading it on the deadline path.
                    let blocking_handoff_response = worker_cap_ms.map(|cap| {
                        BlockingCapHandoff::prepare(
                            ctx.bash_background(),
                            &task_id,
                            &session_for_spawn,
                            &request_id_for_spawn,
                            cap,
                            wait_limit_caller,
                            format_context_for_spawn
                                .bash_watch_available
                                .unwrap_or(worker_session),
                            format_context_for_spawn.bash_hint_names,
                        )
                    });
                    if let Some(tx) = spawn_control_tx.take() {
                        let _ = tx.send(BashSpawnControl::Foreground {
                            task_id,
                            session_id: session_for_spawn.clone(),
                            project_root,
                            storage_dir,
                            deadline,
                            // A capped blocking wait detaches at its deadline.
                            block_to_completion: (settings.block_to_completion || settings.wait)
                                && worker_cap_ms.is_none(),
                            structured_output: settings.structured_output,
                            blocking_intent: settings.block_to_completion || settings.wait,
                            timeout: settings.timeout,
                            wait_window_ms,
                            detach_on_user_message,
                            worker_session,
                            worker_cap_ms,
                            blocking_handoff_response,
                            remote_handback,
                        });
                    }
                    response
                })
            }),
            submit_cancel,
        )
    });

    let executor = Arc::clone(executor);
    let completion_tx = completion_tx.clone();
    let poll_touch_tx = poll_touch_tx.clone();
    let task_metrics = Arc::clone(metrics);
    let root_for_task = root.clone();
    use crate::tool_gate::ReplyToolAvailability;
    let availability = format_context.reply_availability.clone();
    let finish = async move {
        let _response_task = ResponseTaskGuard::new(&task_metrics);
        // A task exists before the runner copies inputs. Publish its detach
        // target now so cancellation and module replacement can return its ID.
        let register_capture_target = |response: &Response| {
            let task_id = response.data.get("task_id")?.as_str()?.to_owned();
            let target = drain::BashDetachTarget {
                reply_cache: spawn_ctx
                    .bash_background()
                    .drain_reply_cache(&task_id, &session_id),
                run_scoped,
                task_id,
                session_id: session_id.clone(),
                wait_mode: capture_wait_mode,
                worker_session,
                server_completion: owns_command,
                late_results: cancel.late_results,
                registry: spawn_ctx.bash_background().clone(),
                request_id: request_id.clone(),
                ver,
                flags,
                format_context: format_context.clone(),
            };
            task_metrics
                .held_bash_calls
                .set_detach_target(route, corr, target.clone());
            let capture_phase = if capture_wait_mode {
                drain::BashHoldPhase::Wait
            } else if blocking_intent {
                drain::BashHoldPhase::Block
            } else {
                drain::BashHoldPhase::Foreground
            };
            task_metrics
                .held_bash_calls
                .set_phase(route, corr, capture_phase);
            if let Ok(guard) = task_metrics.lifecycle_probe.lock() {
                if let Some(probe) = guard.as_ref() {
                    probe.bash_foreground_wait(route, corr, capture_phase.label());
                }
            }
            #[cfg(any(test, all(unix, feature = "test-hooks")))]
            if let Some(timing) = &timing_for_test {
                timing.capture_registered.notify_one();
            }
            Some(target)
        };
        let mut capture_target = None;
        let spawn_request_id = request_id.clone();
        let spawn_future = async move {
            match spawn_submission.await {
                Ok(rx) => await_executor_response(rx, spawn_request_id.clone()).await,
                Err(error) => Response::error(
                    &spawn_request_id,
                    "execution_failed",
                    format!("bash submission worker failed: {error}"),
                ),
            }
        };
        tokio::pin!(spawn_future);
        let mut answered_startup = false;
        let mut explicit_open_at_startup = false;
        let spawn_response = tokio::select! {
            biased;
            response = &mut spawn_future => response,
            _ = async {
                #[cfg(any(test, all(unix, feature = "test-hooks")))]
                if let Some(timing) = &timing_for_test {
                    return timing.startup.wait().await;
                }
                #[cfg(feature = "test-timing-hooks")]
                match receipt.startup_clock_for_test() {
                    // Execution-handoff fixtures test commands that have started.
                    // Let control/output files, process creation and task records
                    // finish first; a startup refusal tests a different outcome.
                    Some(crate::bash_background::StartupClockForTest::Frozen) => {
                        return std::future::pending::<()>().await;
                    }
                    Some(crate::bash_background::StartupClockForTest::Expired) => return,
                    None => {},
                }
                reply_budget.sleep_until(startup_deadline).await;
            } => {
                // Settling the receipt is the one synchronization point with
                // the startup job: it takes the receipt lock that every commit
                // takes, so the outcome read here is final (see `SpawnReceipt`).
                let outcome = receipt.expire();
                if outcome == crate::bash_background::StartupOutcome::Refused {
                    task_metrics.step_order.shell_ended_without_task(route, corr);
                    spawn_cancel.request_cancel();
                }
                // An in-process rewrite has no task id to hand off, so its
                // reply is the only way to learn what it did. It is normally a
                // file read or a small edit; give it a short bounded wait.
                let settled = if outcome == crate::bash_background::StartupOutcome::Inline {
                    #[cfg(any(test, all(unix, feature = "test-hooks")))]
                    if let Some(timing) = &timing_for_test {
                        tokio::select! {
                            biased;
                            response = &mut spawn_future => Some(response),
                            _ = timing.inline_settle.wait() => None,
                        }
                    } else {
                        reply_budget.timeout_at(reply_budget.cap(reply_budget.now() + INLINE_STARTUP_SETTLE), &mut spawn_future).await.ok()
                    }
                    #[cfg(not(any(test, all(unix, feature = "test-hooks"))))]
                    reply_budget.timeout_at(reply_budget.cap(reply_budget.now() + INLINE_STARTUP_SETTLE), &mut spawn_future).await.ok()
                } else if !owns_command && matches!(outcome, crate::bash_background::StartupOutcome::Task(_)) && blocking_cap_ms.is_some() {
                    let wait_deadline = reply_budget.cap(received_at + Duration::from_millis(blocking_cap_ms.unwrap()));
                    reply_budget.timeout_at(wait_deadline, &mut spawn_future).await.ok()
                } else {
                    None
                };
                match settled {
                    Some(response) => response,
                    None => {
                        let startup_steps = receipt.startup_step_snapshot();
                        let not_started = matches!(&outcome, crate::bash_background::StartupOutcome::Task(task_id) if spawn_ctx.bash_background().runon_not_started(task_id, &session_id));
                        let response = startup_deadline_response(&request_id, &outcome, startup_window, blocking_cap_ms, owns_command, wait_limit_caller, format_context.bash_watch_available.unwrap_or(worker_session), format_context.bash_hint_names, &executor, &root_for_task, &spawn_cancel, admitted.load(Ordering::Relaxed), startup_steps.current(), not_started);
                        capture_target = register_capture_target(&response);
                        let response = if blocking_intent && capture_deadline.is_some() {
                            if let Some(task_id) = response.data["task_id"].as_str().map(str::to_owned) {
                                reply_budget.timeout_at(reply_budget.deadline, warn_if_runon_capture_missing(spawn_ctx.bash_background().clone(), task_id, session_id.clone(), copy_response(&response))).await.unwrap_or_else(|_| with_capture_warning(&response))
                            } else { response }
                        } else {
                            let reply = await_runon_launch_reply(spawn_ctx.bash_background().clone(), &session_id, &response, capture_deadline, &cancel, &claim, owns_command, Some(capture_reply_deadline), background_runon, reply_budget).await.unwrap_or(response);
                            foreground_runon_reply(reply, foreground_runon_deadline.map(|at| reply_budget.io_deadline(at)), background_runon, &cancel, foreground_runon_timeout, startup_window, worker_session, format_context.bash_watch_available.unwrap_or(worker_session), format_context.bash_hint_names).0
                        };
                        // This task runs on the shared subc runtime outside any session scope.
                        let session = log_ctx::SessionContext::new(session_id.clone(), log_issuer.as_deref());
                        log_ctx::with_context(Some(session), || {
                            crate::slog_warn!("bash startup reply deadline channel={} corr={corr} elapsed_ms={} admitted={} code={} steps={}", route.channel, received_at.elapsed().as_millis(), admitted.load(Ordering::Relaxed), response.data.get("code").and_then(Value::as_str).unwrap_or("promoted"), startup_steps.format_steps());
                        });
                        let caller_waits = !cancel.connection.is_cancelled() && !cancel.route.is_cancelled() && claim.try_claim_for_wait_task();
                        let mut result = if caller_waits {
                            let mut result = bash_result_from_response(response, &format_context);
                            if let (Some(candidate), Some(key)) = (&awaited, promoted_task(&result.response)) {
                                let opened = candidate.open(spawn_ctx.bash_background(), key, Some(reply_budget)).await;
                                explicit_open_at_startup = true;
                                set_awaited_handoff_text(&mut result, opened);
                            }
                            let awaited = awaited_promotion.as_ref().filter(|_| !cancel.drain.is_active());
                            Some(finalize_timed_promotion_reply(result, spawn_ctx.bash_background(), awaited, None, reply_budget).await)
                        } else {
                            None
                        };
                        receipt.select_launch_reply(result.as_mut().map(|r| &mut r.response));
                        send_bash_fast_handoff(&completion_tx, &task_metrics, route, corr, flags, ver, root_for_task.clone(), request_id.clone(), result, spawn_ctx.bash_background()).await;
                        answered_startup = true;
                        (&mut spawn_future).await
                    }
                }
            }
        };
        if spawn_response.data["task_id"].as_str().is_none()
            && task_metrics.step_order.tracks_shell_end(route, corr)
            && !matches!(
                receipt.expire(),
                crate::bash_background::StartupOutcome::Task(_)
            )
        {
            task_metrics
                .step_order
                .shell_ended_without_task(route, corr);
        }
        let spawn_control = spawn_control_rx.await;
        if let Some(candidate) = awaited {
            let key = spawn_response.data["task_id"]
                .as_str()
                .filter(|_| spawn_response.success);
            let caller_waits = !answered_startup
                && !claim.claimed_by_module_loop()
                && !cancel.connection.is_cancelled()
                && !cancel.route.is_cancelled();
            if let Some(key) = key.filter(|_| !explicit_open_at_startup) {
                let handing_back = caller_waits && promoted_task(&spawn_response).is_some();
                let opened = candidate
                    .open(
                        spawn_ctx.bash_background(),
                        key,
                        handing_back.then_some(reply_budget),
                    )
                    .await;
                // A server-owned call that also asked to block still has an
                // inline result if registration fails. It has not handed back a task.
                let stays_held = matches!(
                    &spawn_control,
                    Ok(BashSpawnControl::Foreground {
                        blocking_intent: true,
                        ..
                    })
                );
                if handing_back && (opened || !stays_held) {
                    let mut response = match &spawn_control {
                        Ok(BashSpawnControl::Foreground {
                            detach_on_user_message,
                            ..
                        }) => {
                            let key = key.to_owned();
                            let session = session_id.clone();
                            let ctx = spawn_ctx.clone();
                            let request = request_id.clone();
                            let format = format_context.clone();
                            let wait_mode = *detach_on_user_message;
                            let status = spawn_response.data["status"].clone();
                            let remote = background_runon;
                            tokio::task::spawn_blocking(move || {
                                let _identity =
                                    crate::bash_background::task_identity_scope(identity_for_reply);
                                release_wait_registration(
                                    ctx.bash_background(),
                                    &session,
                                    &key,
                                    wait_mode,
                                );
                                let note = crate::commands::bash_orchestrate::kill_deadline_note(
                                    ctx.bash_background(),
                                    &key,
                                    &session,
                                    worker_session,
                                );
                                let mut launch = bash_background_launch_response(
                                    &request,
                                    &key,
                                    false,
                                    worker_session,
                                    format.bash_watch_available.unwrap_or(worker_session),
                                    format.bash_hint_names,
                                    &note,
                                );
                                launch.data["status"] = status;
                                let launch = if remote {
                                    let copied =
                                        ctx.bash_background().runon_inputs_copied(&key, &session);
                                    with_input_advice(&launch, copied)
                                } else {
                                    launch
                                };
                                finalized_bash_result(
                                    launch,
                                    &ctx,
                                    &session,
                                    &format,
                                    allow_bg_completions,
                                    repeat,
                                )
                            })
                            .await
                            .ok()
                        }
                        _ => {
                            let text = spawn_text_rx.await.unwrap_or_else(|_| {
                                crate::subc_format::format_response_with_context(
                                    "bash",
                                    &spawn_response,
                                    &format_context,
                                )
                            });
                            Some(ToolCallResult {
                                text,
                                response: spawn_response,
                            })
                        }
                    };
                    if let Some(result) = &mut response {
                        set_awaited_handoff_text(result, opened);
                    }
                    send_bash_deferred_completion(
                        &completion_tx,
                        &task_metrics,
                        route,
                        corr,
                        flags,
                        ver,
                        root_for_task,
                        request_id,
                        claim
                            .try_claim_for_wait_task()
                            .then_some(response)
                            .flatten(),
                        false,
                    )
                    .await;
                    return;
                }
            }
        }
        let blocking_wait = matches!(
            &spawn_control,
            Ok(BashSpawnControl::Foreground {
                blocking_intent: true,
                ..
            })
        );
        if !answered_startup && !blocking_wait && capture_deadline.is_some() {
            capture_target = register_capture_target(&spawn_response);
            if let Some(response) = await_runon_launch_reply(
                spawn_ctx.bash_background().clone(),
                &session_id,
                &spawn_response,
                capture_deadline,
                &cancel,
                &claim,
                owns_command,
                Some(capture_reply_deadline),
                background_runon,
                reply_budget,
            )
            .await
            {
                let (response, _) = foreground_runon_reply(
                    response,
                    foreground_runon_deadline.map(|at| reply_budget.io_deadline(at)),
                    background_runon,
                    &cancel,
                    foreground_runon_timeout,
                    startup_window,
                    worker_session,
                    format_context
                        .bash_watch_available
                        .unwrap_or(worker_session),
                    format_context.bash_hint_names,
                );
                let mut result = if claim.try_claim_for_wait_task() {
                    let result = bash_result_from_response(response, &format_context);
                    let awaited = awaited_promotion
                        .as_ref()
                        .filter(|_| !cancel.drain.is_active());
                    Some(
                        finalize_timed_promotion_reply(
                            result,
                            spawn_ctx.bash_background(),
                            awaited,
                            None,
                            reply_budget,
                        )
                        .await,
                    )
                } else {
                    None
                };
                receipt.select_launch_reply(result.as_mut().map(|r| &mut r.response));
                send_bash_fast_handoff(
                    &completion_tx,
                    &task_metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root_for_task.clone(),
                    request_id.clone(),
                    result,
                    spawn_ctx.bash_background(),
                )
                .await;
                answered_startup = true;
            }
        }
        if !answered_startup
            && (claim.claimed_by_module_loop()
                || capture_target.is_some()
                    && (cancel.connection.is_cancelled() || cancel.route.is_cancelled()))
        {
            // The held call was answered elsewhere. Release any local launch
            // failure now rather than waiting for the reply watchdog to drop
            // its reference to the startup timing data.
            receipt.select_launch_reply(None);
            if claim.try_claim_for_wait_task() {
                if let Some(target) = capture_target.take() {
                    let _ =
                        tokio::task::spawn_blocking(move || detach_held_bash_sync(target, true))
                            .await;
                }
            }
            send_bash_deferred_completion(
                &completion_tx,
                &task_metrics,
                route,
                corr,
                flags,
                ver,
                root_for_task.clone(),
                request_id.clone(),
                None,
                false,
            )
            .await;
            return;
        }
        if answered_startup {
            // A slow startup may settle after its caller has already received
            // the task id. Promotion/persistence must not hold that reply open.
            if !claim.claimed_by_module_loop() {
                if let Ok(BashSpawnControl::Foreground {
                    task_id,
                    session_id,
                    detach_on_user_message,
                    ..
                }) = spawn_control
                {
                    let target = drain::BashDetachTarget {
                        reply_cache: spawn_ctx
                            .bash_background()
                            .drain_reply_cache(&task_id, &session_id),
                        run_scoped,
                        task_id,
                        session_id,
                        wait_mode: detach_on_user_message,
                        worker_session,
                        server_completion,
                        late_results: cancel.late_results,
                        registry: spawn_ctx.bash_background().clone(),
                        request_id,
                        ver,
                        flags,
                        format_context,
                    };
                    if blocking_cap_ms.is_some() && worker_session && !server_completion {
                        // Keep a delegated worker's implicit command timeout at least
                        // one wait interval away; an explicit timeout is never extended.
                        tokio::task::spawn_blocking(move || {
                            target.registry.renew_hard_kill(
                                &target.task_id,
                                &target.session_id,
                                Duration::from_millis(worker_wait_max_ms),
                            );
                            detach_held_bash_sync(target, false);
                        });
                    } else {
                        detach_held_bash_in_background(target, false);
                    }
                }
            }
            return;
        }
        match spawn_control {
            Ok(BashSpawnControl::Immediate) => {
                let text = spawn_text_rx.await.unwrap_or_else(|_| {
                    crate::subc_format::format_response_with_context(
                        "bash",
                        &spawn_response,
                        &format_context,
                    )
                });
                let result = ToolCallResult {
                    text,
                    response: spawn_response,
                };
                let fatal = response_is_fatal_panic(&result.response);
                let mut result = claim.try_claim_for_wait_task().then_some(result);
                receipt.select_launch_reply(result.as_mut().map(|r| &mut r.response));
                send_bash_deferred_completion(
                    &completion_tx,
                    &task_metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root_for_task,
                    request_id,
                    result,
                    fatal,
                )
                .await;
            }
            Ok(BashSpawnControl::Foreground {
                task_id,
                session_id,
                project_root,
                storage_dir,
                deadline,
                block_to_completion,
                structured_output,
                blocking_intent,
                timeout,
                wait_window_ms,
                detach_on_user_message,
                worker_session,
                worker_cap_ms,
                blocking_handoff_response,
                remote_handback,
            }) => {
                let phase = if detach_on_user_message {
                    drain::BashHoldPhase::Wait
                } else if blocking_intent {
                    drain::BashHoldPhase::Block
                } else {
                    drain::BashHoldPhase::Foreground
                };
                task_metrics.held_bash_calls.set_phase(route, corr, phase);
                let _deferred_wait = DeferredBashWaitGuard::new(&task_metrics);
                let deadline_target = drain::BashDetachTarget {
                    reply_cache: spawn_ctx
                        .bash_background()
                        .drain_reply_cache(&task_id, &session_id),
                    run_scoped,
                    task_id: task_id.clone(),
                    session_id: session_id.clone(),
                    wait_mode: detach_on_user_message,
                    worker_session,
                    server_completion,
                    late_results: cancel.late_results,
                    registry: spawn_ctx.bash_background().clone(),
                    request_id: request_id.clone(),
                    ver,
                    flags,
                    format_context: format_context.clone(),
                };
                let repeat_for_deadline = repeat.clone();
                let wait_future = run_deferred_bash_wait(
                    executor,
                    completion_tx.clone(),
                    poll_touch_tx,
                    task_metrics.clone(),
                    route,
                    corr,
                    flags,
                    ver,
                    root_for_task.clone(),
                    request_id.clone(),
                    task_id,
                    session_id,
                    log_issuer,
                    project_root,
                    storage_dir,
                    deadline,
                    block_to_completion,
                    structured_output,
                    timeout,
                    wait_window_ms,
                    detach_on_user_message,
                    wait_limit_caller,
                    worker_cap_ms,
                    remote_handback,
                    format_context,
                    cancel,
                    claim.clone(),
                    repeat,
                    allow_bg_completions,
                    server_completion,
                    reply_budget,
                    awaited_promotion.clone(),
                );
                // Continue awaiting the executor result after sending the caller
                // a background task id: a later panic must still stop the module.
                // Dropping a JoinHandle leaves that observer running, unlike
                // dropping the future itself. Reserve the reply only once ready.
                let mut wait_task = tokio::spawn(ReplyToolAvailability::scope(
                    ReplyToolAvailability::current(),
                    wait_future,
                ));
                let reply_deadline = if server_completion {
                    reply_budget.deadline
                } else {
                    reply_budget.cap(deadline + PENDING_POLL_INTERVAL * 2)
                };
                tokio::select! {
                    biased;
                    _ = &mut wait_task => {}
                    _ = async {
                        #[cfg(any(test, all(unix, feature = "test-hooks")))]
                        if let Some(timing) = &timing_for_test {
                            timing.reply.wait().await;
                            if !timing.reply_uses_clock {
                                return;
                            }
                        }
                        wait_for_bash_reply_deadline(reply_deadline, reply_budget).await;
                    } => {
                        if claim.claim_for_deadline_handoff() {
                            task_metrics.step_order.moved_to_background(route, corr);
                            if program_held {
                                let held_frame = match running_hold_frame(&deadline_target, route, corr, !matches!(bind_trust, BindTrust::Untrusted)).await {
                                    Ok(frame) => frame,
                                    Err(error) => {
                                        log::warn!("running hold could not be persisted: {error}");
                                        let result = bash_result_from_response(Response::error(&request_id, "database_unavailable", "Call ledger is unavailable"), &deadline_target.format_context);
                                        send_bash_deferred_completion(&completion_tx, &task_metrics, route, corr, flags, ver, root_for_task, request_id, Some(result), false).await;
                                        return;
                                    }
                                };
                                detach_held_bash_in_background(deadline_target, false);
                                let _ = send_counted_channel(&completion_tx, &task_metrics.bash_deferred_queued, BashDeferredCompletion {
                                    route, corr, flags, ver, root: root_for_task, request_id,
                                     result: None, held_frame, display_handoff: None, fatal: false, settles_hold: true,
                                }).await;
                                return;
                            }
                            let response = blocking_handoff_response.map(|handoff| handoff.choose(&deadline_target.registry, &deadline_target.task_id, &deadline_target.session_id)).unwrap_or_else(|| deadline_handoff_response(&request_id, &deadline_target.task_id, wait_window_ms, worker_session, deadline_target.format_context.bash_watch_available.unwrap_or(worker_session), deadline_target.format_context.bash_hint_names));
                            // Status-bar formatting can wait on diagnostic-cache or
                            // fleet-reader mutexes, so omit it from the deadline reply.
                            // Recording repeated calls only updates in-memory state.
                            let mut result = bash_result_from_response(response, &deadline_target.format_context);
                            if let Some(repeat) = repeat_for_deadline {
                                repeat.observe(&spawn_ctx, &mut result.response, &mut result.text);
                            }
                            let result = finalize_timed_promotion_reply(result, &deadline_target.registry, awaited_promotion.as_ref(), None, reply_budget).await;
                            #[cfg(test)]
                            let detached = timing_for_test.clone();
                            tokio::task::spawn_blocking(move || {
                                detach_held_bash_sync(deadline_target, false);
                                #[cfg(test)]
                                if let Some(timing) = detached {
                                    timing.deadline_detached.notify_one();
                                }
                            });
                            send_bash_fast_handoff(&completion_tx, &task_metrics, route, corr, flags, ver, root_for_task, request_id, Some(result), spawn_ctx.bash_background()).await;
                        }
                    }
                }
            }
            Err(_) => {
                let mut result = bash_result_from_response(spawn_response, &format_context);
                let fatal = response_is_fatal_panic(&result.response);
                receipt.select_launch_reply(Some(&mut result.response));
                send_bash_deferred_completion(
                    &completion_tx,
                    &task_metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root_for_task,
                    request_id,
                    Some(result),
                    fatal,
                )
                .await;
            }
        }
    };
    tokio::spawn(ReplyToolAvailability::scope(availability, finish));
}

fn log_runon_refusal(route: RouteChannel, session: &str, response: &Response) {
    if response.success {
        return;
    }
    let code = response.data["code"].as_str().unwrap_or("unknown");
    let classification = if crate::exec_remote::read_policy_unavailable(response) {
        "unavailable"
    } else {
        "refused"
    };
    let ask_route = match crate::access_policy::current_ask_route() {
        crate::access_policy::AskRoute::Missing => "missing",
        crate::access_policy::AskRoute::Lowered => "lowered",
        crate::access_policy::AskRoute::Plugin { .. } => "plugin",
        crate::access_policy::AskRoute::Elicitation { .. } => "elicitation",
        crate::access_policy::AskRoute::Deny => "deny",
        crate::access_policy::AskRoute::Consent { .. } => "consent",
        crate::access_policy::AskRoute::Unavailable => "unavailable",
        crate::access_policy::AskRoute::Fork { .. } => "fork",
    };
    crate::slog_info!(
        "runon refused: session={:?} route={} request={:?} grant_scope={:?} grant_denial={:?} ask_route={} classification={} code={} reason={:?}",
        session,
        route,
        response.id,
        crate::access_policy::current_scope(),
        crate::access_policy::scope_grants_denial(),
        ask_route,
        classification,
        code,
        response.data["message"].as_str().unwrap_or("unknown"),
    );
}

async fn wait_for_bash_reply_deadline(
    deadline: Instant,
    reply_budget: crate::blocking_wait::ReplyBudget,
) {
    // Fixtures that test a reply produced by the wait task itself, such as a
    // failed promotion, hold this timer. Otherwise a slow runner lets the
    // deadline handoff answer first with its "still running" reply. While held,
    // the wait task's own reply is the only one, and finishing it ends the
    // select that awaits this timer.
    #[cfg(any(test, feature = "test-timing-hooks"))]
    if std::env::var("AFT_TEST_SUBC_BASH_REPLY_TIMER").as_deref() == Ok("held") {
        return std::future::pending::<()>().await;
    }
    #[cfg(any(test, feature = "test-timing-hooks"))]
    let promotion_gate =
        std::env::var_os("AFT_TEST_SUBC_BASH_PROMOTE_GATE_DIR").map(std::path::PathBuf::from);
    #[cfg(any(test, feature = "test-timing-hooks"))]
    if promotion_gate.is_some() {
        assert!(
            deadline < reply_budget.deadline,
            "started promotion selected reply deadline {deadline:?}, not before the transport budget's deadline {:?}",
            reply_budget.deadline,
        );
    }
    reply_budget.sleep_until(deadline).await;
    // The fixture tests a promotion after its executor job has started.
    #[cfg(any(test, feature = "test-timing-hooks"))]
    if let Some(dir) = promotion_gate {
        let started = dir.join("started");
        while !started.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

#[cfg(test)]
mod runon_refusal_log_tests {
    use super::*;

    #[test]
    fn runon_refusal_logs_checked_scope_route_and_unavailable_or_refused_reason() {
        let scope = crate::db::access_grants::ScopeKey {
            owner: "worker-owner".into(),
            scope_ref: "worker-scope".into(),
            epoch: 7,
        };
        let _scope = crate::access_policy::scope_guard(Some(scope));
        let _ask = crate::access_policy::ask_route_guard(Some(
            crate::access_policy::AskRoute::Unavailable,
        ));
        for (code, classification) in [
            ("remote_run_refused", "refused"),
            ("grants_unavailable", "unavailable"),
            ("read_deadline_exceeded", "unavailable"),
        ] {
            let response = Response::error("runon-call", code, "reason\ncontinued");
            let (_, lines) = crate::logging::capture_log_lines(|| {
                log_runon_refusal(route_key(4855, 2), "worker-session", &response);
            });
            assert_eq!(lines.len(), 1, "{lines:?}");
            let line = &lines[0];
            for field in [
                "runon refused:",
                "session=\"worker-session\"",
                "route=4855@2",
                "request=\"runon-call\"",
                "scope_ref: \"worker-scope\"",
                "epoch: 7",
                "grant_denial=None",
                "ask_route=unavailable",
                &format!("classification={classification}"),
                &format!("code={code}"),
                "reason=\"reason\\ncontinued\"",
            ] {
                assert!(line.contains(field), "missing {field}: {line}");
            }
        }
        let (_, lines) = crate::logging::capture_log_lines(|| {
            log_runon_refusal(
                route_key(4855, 2),
                "worker-session",
                &Response::success("accepted", json!({})),
            );
        });
        assert!(lines.is_empty(), "{lines:?}");
    }
}

#[cfg(test)]
mod suspend_deadline_tests {
    use super::*;
    use futures_util::FutureExt;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[tokio::test]
    async fn bash_reply_deadline_is_due_on_first_resume_poll() {
        let suspend = Box::leak(Box::new(AtomicU64::new(0)));
        let receipt = Instant::now();
        let budget =
            crate::blocking_wait::ReplyBudget::new(receipt, None).with_suspend_clock(suspend);
        let deadline = receipt + Duration::from_secs(270);
        assert!(wait_for_bash_reply_deadline(deadline, budget)
            .now_or_never()
            .is_none());
        suspend.store(2_000_000, Ordering::SeqCst);
        assert!(wait_for_bash_reply_deadline(deadline, budget)
            .now_or_never()
            .is_some());
        assert!(
            Instant::now() < deadline,
            "command's awake-time kill clock is untouched"
        );
    }
}

fn deadline_handoff_response(
    request_id: &str,
    task_id: &str,
    wait_window_ms: u64,
    worker_session: bool,
    bash_watch_available: bool,
    hints: BashHintNames,
) -> Response {
    Response::success(
        request_id,
        json!({
            "output": crate::commands::bash_orchestrate::format_promotion_message(task_id, None, wait_window_ms, worker_session, bash_watch_available, hints),
            "task_id": task_id, "status": "running",
        }),
    )
}

/// How long the startup reply deadline waits for an in-process bash rewrite
/// that committed before the deadline. The startup budget is at most 20 s
/// under the 25 s client transport class, so this keeps the reply inside it.
const INLINE_STARTUP_SETTLE: Duration = Duration::from_millis(1500);

/// The reply a bash call gets when its startup reply budget expires, built
/// from the receipt's final state. Every branch answers definitely whether the
/// command runs: refused means it was not started and never will be; a
/// committed task is handed off by id; anything else is a typed
/// outcome-unknown error that says how to find out.
#[allow(clippy::too_many_arguments)]
fn startup_deadline_response(
    request_id: &str,
    outcome: &crate::bash_background::StartupOutcome,
    startup_window: u64,
    blocking_cap_ms: Option<u64>,
    server_completion: bool,
    wait_limit_caller: WaitLimitCaller,
    bash_watch_available: bool,
    hints: BashHintNames,
    executor: &Executor,
    root: &ProjectRootId,
    cancellation: &JobCancellation,
    admitted: bool,
    slow_step: crate::bash_background::BashStartupStep,
    not_started: bool,
) -> Response {
    use crate::bash_background::StartupOutcome;
    match outcome {
        StartupOutcome::Task(task_id) if !server_completion && blocking_cap_ms.is_some() => {
            let cap = blocking_cap_ms.unwrap();
            Response::success(request_id, json!({
                "output": unread_wait_limit_message(
                    task_id, cap, wait_limit_caller, bash_watch_available, hints, not_started,
                ),
                "duration_ms": cap,
                "task_id": task_id,
                "status": "running",
            }))
        }
        StartupOutcome::Task(task_id) if !server_completion => deadline_handoff_response(
            request_id,
            task_id,
            startup_window,
            wait_limit_caller.is_worker(),
            bash_watch_available,
            hints,
        ),
        // A server-owned call is never handed off: once this reply goes out,
        // its local task is killed (a remote one keeps running). Either way
        // the command did start, so the caller must not treat it as not run.
        StartupOutcome::Task(task_id) => Response::error_with_data(
            request_id,
            "outcome_unknown_startup_deadline",
            format!(
                "bash startup exceeded its reply budget after the command started as task {task_id}; a server-owned call cannot be handed off, so a local task is stopped and may have run partly. {hint}",
                hint = if crate::tool_gate::reply_tool_available("bash_status") { format!("Inspect it with bash_status {task_id}; never rerun the command automatically") } else { "Never rerun the command automatically".into() },
            ),
            json!({ "task_id": task_id }),
        ),
        StartupOutcome::Inline => Response::error(
            request_id,
            "outcome_unknown_startup_deadline",
            format!(
                "bash startup exceeded its reply budget while the command was running in-process as a rewrite (a file read, search or edit) and it did not finish within {} ms; it may have run, and it has no task id. Check the files it touches before rerunning it",
                INLINE_STARTUP_SETTLE.as_millis()
            ),
        ),
        StartupOutcome::Refused => startup_refusal_response(
            request_id,
            executor,
            root,
            cancellation,
            admitted,
            slow_step,
        ),
    }
}

/// Only called once the receipt is refused: process creation and in-process
/// rewrites both commit through that receipt, and a refused receipt never
/// commits, so every reason here can say the command was not started.
fn startup_refusal_response(
    request_id: &str,
    executor: &Executor,
    root: &ProjectRootId,
    cancellation: &JobCancellation,
    admitted: bool,
    slow_step: crate::bash_background::BashStartupStep,
) -> Response {
    if admitted {
        return Response::error(request_id, "bash_start_deadline", format!(
            "bash startup reply budget expired during {} before process creation committed; process creation is now refused, so the command was not started and will not start",
            slow_step.description()
        ));
    }
    if let Some(writer) = executor
        .try_root_job_snapshots(root, Some(cancellation))
        .and_then(|jobs| jobs.into_iter().find(|job| job.lane == Lane::Mutating))
    {
        // The scheduler reserves the lane before the worker takes the epoch
        // gate and enters the startup callback. That occupant can be this call,
        // not a different job blocking it. Request IDs alone are not identity.
        let message = if writer.is_current {
            format!("bash startup deadline: queued for executor admission or scheduler lock; slow startup step: {}; command was not started", slow_step.description())
        } else {
            format!("bash startup deadline: queued behind root Mutating job {} ({}); slow startup step: {}; command was not started", writer.request_id, writer.command, slow_step.description())
        };
        crate::slog_warn!(
            "bash startup admission: request_id={request_id} occupant_request_id={} lane={:?} job_id={} age_ms={} execution_started={} own_job={}",
            writer.request_id, writer.lane, writer.job_id, writer.started_age_ms,
            writer.execution_started, writer.is_current,
        );
        return Response::error_with_data(
            request_id,
            "bash_start_deadline",
            message,
            json!({
                "detail": {
                    "job_id": writer.job_id,
                    "age_ms": writer.started_age_ms,
                    "execution_started": writer.execution_started,
                    "own_job": writer.is_current,
                }
            }),
        );
    }
    if executor
        .try_dispatch_liveness_snapshot()
        .is_some_and(|snapshot| {
            snapshot.running.interactive + snapshot.running.maintenance >= executor.pool_size()
        })
    {
        return Response::error(request_id, "bash_start_deadline", format!("bash startup deadline: executor workers saturated; slow startup step: {}; command was not started", slow_step.description()));
    }
    Response::error(request_id, "bash_start_deadline", format!("bash startup deadline: queued for executor admission or scheduler lock; slow startup step: {}; command was not started", slow_step.description()))
}

#[allow(clippy::too_many_arguments)]
async fn run_deferred_bash_wait(
    executor: Arc<Executor>,
    completion_tx: mpsc::Sender<BashDeferredCompletion>,
    poll_touch_tx: mpsc::Sender<ProjectRootId>,
    metrics: Arc<DispatchPathMetrics>,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    task_id: String,
    session_id: String,
    log_issuer: Option<String>,
    project_root: Option<PathBuf>,
    storage_dir: PathBuf,
    deadline: Instant,
    block_to_completion: bool,
    structured_output: bool,
    timeout: Option<u64>,
    wait_window_ms: u64,
    detach_on_user_message: bool,
    wait_limit_caller: WaitLimitCaller,
    worker_cap_ms: Option<u64>,
    remote_handback: Option<(Instant, u64)>,
    format_context: crate::subc_format::FormatContext,
    cancel: BashWaitCancel,
    claim: Arc<drain::BashCallClaim>,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
    allow_bg_completions: bool,
    server_completion: bool,
    reply_budget: crate::blocking_wait::ReplyBudget,
    awaited_promotion: Option<AwaitedPromotion>,
) {
    let worker_session = wait_limit_caller.is_worker();
    let run_scoped = cancel.run_scope.is_some();
    let Some(wait_ctx) = executor.actor_context(&root) else {
        if claim.claimed_by_deadline() {
            return;
        }
        send_bash_deferred_completion(
            &completion_tx,
            &metrics,
            route,
            corr,
            flags,
            ver,
            root,
            request_id,
            None,
            false,
        )
        .await;
        return;
    };
    let registry = wait_ctx.bash_background().clone();
    // Arming takes the task-state lock, so keep it off the loop that processes
    // protocol frames, just like status reads. The one-shot retains an exit
    // that precedes our first select.
    let (exit_tx, exit_rx) = oneshot::channel();
    let observer_registry = registry.clone();
    let observer_task = task_id.clone();
    let observer_session = session_id.clone();
    let exit_observer = tokio::task::spawn_blocking(move || {
        observer_registry.observe_foreground_exit(&observer_task, &observer_session, move || {
            let _ = exit_tx.send(());
        })
    })
    .await
    .unwrap_or(None);
    let mut exit_rx = exit_observer.as_ref().map(|_| exit_rx);
    // Look at the task once before the first wait, closing the gap between the
    // spawn's initial status read and arming: an exit, the end of a job or a
    // message in that gap announces itself to nobody.
    let mut initial_observation = true;
    let door_window_ms = crate::commands::bash_orchestrate::resolve_foreground_wait_window_ms(
        wait_ctx.config().foreground_wait_window_ms,
    );
    let ordinary_promotion_at = (!block_to_completion).then_some(deadline);
    let mut promotion_at = ordinary_promotion_at;
    let announcements = || held_wait::Announcements::new(&registry, &cancel.drain);
    let mut announced = announcements();
    // False while nothing would announce the end of the command.
    let mut end_is_announced = true;
    let mut progress = wait_ctx.request_handles_progress(&request_id).then(|| {
        crate::bash_background::progress::BashProgressPump::new(
            &wait_ctx,
            task_id.clone(),
            session_id.clone(),
            request_id.clone(),
        )
    });
    // Progress frames are cut from the output as it grows, which nothing
    // announces, so a call that streams them keeps looking.
    let streams_progress = progress.is_some();
    // From here the module loop can answer this call and detach its command
    // without this task, should the executor polls below stall.
    metrics.held_bash_calls.set_detach_target(
        route,
        corr,
        drain::BashDetachTarget {
            reply_cache: registry.drain_reply_cache(&task_id, &session_id),
            run_scoped,
            task_id: task_id.clone(),
            session_id: session_id.clone(),
            wait_mode: detach_on_user_message,
            worker_session,
            server_completion,
            late_results: cancel.late_results,
            registry: registry.clone(),
            request_id: request_id.clone(),
            ver,
            flags,
            format_context: format_context.clone(),
        },
    );
    // The phase was set when the spawn reported its foreground control (from
    // `blocking_intent`, not the capped `block_to_completion` flag this wait
    // receives); the detach target above is what moves the census off
    // `bash:spawning`. Publish the stored phase together with the detach so a
    // test waiting on this event sees exactly what a drain census taken next
    // would report for this call.
    if let Some(foreground_phase) = metrics.held_bash_calls.phase(route, corr) {
        #[cfg(feature = "test-hooks")]
        if let Some(dir) = std::env::var_os("AFT_TEST_CONFORMANCE_BASH_WAIT_READY") {
            let marker =
                PathBuf::from(dir).join(format!("{}-{}-{corr}", route.channel, route.epoch));
            if let Err(error) = std::fs::write(&marker, b"ready") {
                log::warn!(
                    "cannot write bash wait marker {}: {error}",
                    marker.display()
                );
            }
        }
        if let Ok(guard) = metrics.lifecycle_probe.lock() {
            if let Some(probe) = guard.as_ref() {
                probe.bash_foreground_wait(route, corr, foreground_phase.label());
                probe.bash_command_wait_ready(route, corr);
            }
        }
    }
    #[cfg(all(unix, feature = "test-hooks"))]
    let mut first_read_reported = false;
    loop {
        tokio::select! {
            _ = claim.module_loop_claimed() => {
                // The module loop sent the terminal frame and owns the task's
                // registration; this completion only settles the accounting.
                send_bash_deferred_completion(
                    &completion_tx,
                    &metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root,
                    request_id,
                    None,
                    false,
                )
                .await;
                break;
            }
            _ = cancel.cancelled() => {
                if claim.claimed_by_deadline() {
                    break;
                }
                if claim.claim_for_wait_task() {
                    // Registry locks stay off the frame loop's thread.
                    let registry = registry.clone();
                    let session_id = session_id.clone();
                    let task_id = task_id.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        if !run_scoped {
                            // The command keeps running as a task. Promote it so
                            // its completion is queued for the session like any
                            // background task's (a foreground task's completion
                            // is otherwise marked delivered the moment it ends,
                            // so a session that reconnects never got it), and
                            // tell the session about it on its next bash call.
                            if registry.promote(&task_id, &session_id).is_ok() {
                                registry.note_cancelled_call(&task_id, &session_id);
                            }
                        }
                        release_wait_registration(
                            &registry,
                            &session_id,
                            &task_id,
                            detach_on_user_message,
                        );
                    })
                    .await;
                }
                send_bash_deferred_completion(
                    &completion_tx,
                    &metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root,
                    request_id,
                    None,
                    false,
                )
                .await;
                break;
            }
            observation = async {
                let renew_window = worker_cap_ms.map(|_| {
                    Duration::from_millis(crate::commands::bash_orchestrate::worker_wait_max_ms(&wait_ctx))
                });
                if !initial_observation {
                    held_wait::until_something_may_have_changed(
                        &mut exit_rx,
                        &mut announced,
                        promotion_at,
                        remote_handback.map(|(at, _)| at),
                        &reply_budget,
                        foreground_bash_poll_interval(
                            &root,
                            end_is_announced && !streams_progress,
                            renew_window,
                        ),
                    )
                    .await;
                }
                initial_observation = false;
                announced = announcements();
                observe_deferred_bash_wait(
                    registry.clone(),
                    task_id.clone(),
                    session_id.clone(),
                    detach_on_user_message,
                    worker_session,
                    renew_window,
                    remote_handback.map(|(at, _)| reply_budget.io_deadline(at)),
                )
                .await
            } => {
                let DeferredWaitObservation { target_finished, detach_pending, remote_handback_due, runs_on_build_server, door_opened_at } = observation;
                // Once the observer reported the exit, what is left of the
                // command (its last output, its exit marker) is not announced.
                end_is_announced =
                    runs_on_build_server || (exit_observer.is_some() && exit_rx.is_some());
                #[cfg(all(unix, feature = "test-hooks"))]
                if !target_finished && exit_observer.is_some() && exit_rx.is_none() {
                    if let Some(dir) = std::env::var_os("AFT_TEST_BASH_EARLY_EXIT_DIR") {
                        let _ = std::fs::write(PathBuf::from(dir).join("not-reapable"), b"");
                    }
                }
                // A local task's first status read follows the observer arm.
                // When a test hook refused that arm, report whether this read
                // still found the child running: the test releases the child
                // only then, so the read cannot already see the exit.
                #[cfg(all(unix, feature = "test-hooks"))]
                if !first_read_reported {
                    first_read_reported = true;
                    if !target_finished {
                        if let Some(dir) = std::env::var_os("AFT_TEST_BASH_EXIT_ARM_REFUSED_DIR") {
                            let _ = std::fs::write(PathBuf::from(dir).join("running-after-refused-arm"), b"");
                        }
                    }
                }
                if !target_finished {
                    // tool-provider CONTRACT.md §4.4: supervising a child is
                    // work even when it is silent. Report only after the state
                    // read returns, never from a timer beside a stalled wait.
                    if let Some(progress) = &cancel.keepalive {
                        progress.report();
                    }
                }
                let door_promotion_at = crate::commands::bash_orchestrate::program_door_handback_deadline(
                    block_to_completion || worker_cap_ms.is_some(), door_opened_at, Duration::from_millis(door_window_ms),
                );
                promotion_at = ordinary_promotion_at.into_iter().chain(door_promotion_at).min();
                let door_promotion_wins = door_promotion_at.is_some() && door_promotion_at == promotion_at;
                let promotion_due = promotion_at.is_some_and(|at| reply_budget.now() >= at);
                // While the module drains, every foreground wait (wait:true,
                // block_to_completion, or a plain wait window) is detached into
                // a background task so its request can answer before the drain
                // deadline. The command keeps running and its completion is
                // delivered like any promoted task's.
                let drain_detach_due = cancel.drain.is_active() && !server_completion;
                if let Some(progress) = &mut progress {
                    let _origin = crate::context::progress_origin_guard(&request_id, route.channel, route.epoch, corr);
                    progress.poll(target_finished || detach_pending || promotion_due || drain_detach_due || remote_handback_due, &mut |frame| wait_ctx.emit_progress(frame));
                }
                if !target_finished
                    && !detach_pending
                    && !promotion_due
                    && !drain_detach_due
                    && !remote_handback_due
                {
                    continue;
                }
                let (poll_control_tx, poll_control_rx) = oneshot::channel::<BashPollControl>();
                let (poll_text_tx, poll_text_rx) = oneshot::channel::<String>();
                let root_for_poll = root.clone();
                let request_id_for_poll = request_id.clone();
                let task_id_for_poll = task_id.clone();
                let session_for_poll = session_id.clone();
                let poll_log_session = log_ctx::SessionContext::new(session_id.clone(), log_issuer.as_deref());
                let storage_for_poll = storage_dir.clone();
                let project_root_for_poll = project_root.clone();
                let format_context_for_poll = format_context.clone();
                let claim_for_poll = Arc::clone(&claim);
                let awaited_for_poll = awaited_promotion.clone();

                let poll_rx = executor.submit_async(
                    root_for_poll,
                    Lane::PureRead,
                    request_id.clone(),
                    Box::new(move |ctx| {
                        log_ctx::with_context(Some(poll_log_session), || {
                            let mut poll_text_tx = Some(poll_text_tx);
                            let mut poll_control_tx = Some(poll_control_tx);

                            // Foreground polls only need task state. Terminal snapshots still
                            // return cached output.
                            let Some(snapshot) = crate::commands::bash_orchestrate::poll_bash_status(
                                ctx,
                                &task_id_for_poll,
                                &session_for_poll,
                                project_root_for_poll.as_deref(),
                                &storage_for_poll,
                                0,
                            ) else {
                                if claim_for_poll.answered_elsewhere() {
                                    return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                }
                                if detach_on_user_message {
                                    ctx.bash_background().end_wait_mode_session(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                } else {
                                    ctx.bash_background().unregister_foreground_task(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                }
                                return finish_bash_poll_done(
                                    crate::commands::bash_orchestrate::task_not_found_response(
                                        &request_id_for_poll,
                                        &task_id_for_poll,
                                    ),
                                    ctx,
                                    &session_for_poll,
                                    &format_context_for_poll,
                                    &mut poll_text_tx,
                                    &mut poll_control_tx,
                                    allow_bg_completions,
                                    BashPollControl::Done,

                                );
                            };

                            if drain_detach_due && !snapshot.info.status.is_terminal() {
                                if claim_for_poll.answered_elsewhere() {
                                    return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                }
                                let response =
                                    detach_bash_for_module_drain(
                                        ctx,
                                        &task_id_for_poll,
                                        &session_for_poll,
                                        &request_id_for_poll,
                                        worker_session,
                                        format_context_for_poll
                                            .bash_watch_available
                                            .unwrap_or(worker_session),
                                        format_context_for_poll.bash_hint_names,
                                    );
                                if detach_on_user_message {
                                    ctx.bash_background().end_wait_mode_session(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                } else {
                                    ctx.bash_background().unregister_foreground_task(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                }
                                return finish_bash_poll_done(
                                    response,
                                    ctx,
                                    &session_for_poll,
                                    &format_context_for_poll,
                                    &mut poll_text_tx,
                                    &mut poll_control_tx,
                                    allow_bg_completions,
                                    BashPollControl::HandedOff,

                                );
                            }
                            if detach_on_user_message
                                && !snapshot.info.status.is_terminal()
                                && ctx
                                    .bash_background()
                                    .take_task_wait_mode_detach(&session_for_poll, &task_id_for_poll)
                            {
                                if claim_for_poll.answered_elsewhere() {
                                    return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                }
                                if let Some(awaited) = &awaited_for_poll {
                                    awaited.prepare(ctx.bash_background(), &task_id_for_poll);
                                }
                                let response = crate::commands::bash_orchestrate::detach_wait_mode_bash(
                                    ctx,
                                    &task_id_for_poll,
                                    &session_for_poll,
                                    &request_id_for_poll,
                                    worker_session,
                                    format_context_for_poll
                                        .bash_watch_available
                                        .unwrap_or(worker_session),
                                    format_context_for_poll.bash_hint_names,
                                );
                                ctx.bash_background().end_wait_mode_session(
                                    &session_for_poll,
                                    &task_id_for_poll,
                                );
                                return finish_bash_poll_done(
                                    response,
                                    ctx,
                                    &session_for_poll,
                                    &format_context_for_poll,
                                    &mut poll_text_tx,
                                    &mut poll_control_tx,
                                    allow_bg_completions,
                                    BashPollControl::AwaitedHandback,

                                );
                            }
                            if remote_handback_due && !snapshot.info.status.is_terminal() {
                                // Reserve the reply only after hand-back formatting finishes,
                                // through the same delivery path as other ready results.
                                if claim_for_poll.answered_elsewhere() {
                                    return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                }
                                if let Some(awaited) = &awaited_for_poll {
                                    awaited.prepare(ctx.bash_background(), &task_id_for_poll);
                                }
                                let response = crate::commands::bash_orchestrate::handback_remote_bash(
                                    ctx,
                                    &task_id_for_poll,
                                    &session_for_poll,
                                    &request_id_for_poll,
                                    remote_handback.map_or(0, |(_, waited_ms)| waited_ms),
                                    worker_session,
                                    format_context_for_poll
                                        .bash_watch_available
                                        .unwrap_or(worker_session),
                                    format_context_for_poll.bash_hint_names,
                                );
                                if detach_on_user_message {
                                    ctx.bash_background().end_wait_mode_session(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                } else {
                                    ctx.bash_background().unregister_foreground_task(
                                        &session_for_poll,
                                        &task_id_for_poll,
                                    );
                                }
                                return finish_bash_poll_done(
                                    response,
                                    ctx,
                                    &session_for_poll,
                                    &format_context_for_poll,
                                    &mut poll_text_tx,
                                    &mut poll_control_tx,
                                    allow_bg_completions,
                                    BashPollControl::AwaitedHandback,
                                );
                            }
                            let door_deadline = door_promotion_at.filter(|at| ctx.bash_background()
                                .program_door_wait(&task_id_for_poll, &session_for_poll)
                                .is_some_and(|wait| wait.opened_at + Duration::from_millis(door_window_ms) == *at));
                            let live_promotion_at = ordinary_promotion_at.into_iter().chain(door_deadline).min();
                            match crate::commands::bash_orchestrate::decide_bash_step(
                                snapshot,
                                live_promotion_at.unwrap_or(deadline),
                                live_promotion_at.is_none(),
                                worker_cap_ms.is_some()
                                    && crate::commands::bash_orchestrate::worker_kill_deadline_within_handoff_margin(
                                        ctx.bash_background().hard_kill_remaining(
                                            &task_id_for_poll,
                                            &session_for_poll,
                                        ),
                                    ),
                                reply_budget.now(),
                                &request_id_for_poll,
                            ) {
                                crate::commands::bash_orchestrate::BashStep::Done(mut response) => {
                                    if claim_for_poll.answered_elsewhere() {
                                        return abandon_bash_poll(request_id_for_poll, &mut poll_control_tx);
                                    }
                                    if structured_output && response.success {
                                        crate::commands::bash_orchestrate::attach_structured_output(
                                            ctx,
                                            &mut response,
                                            &task_id_for_poll,
                                            &session_for_poll,
                                        );
                                    }
                                    if detach_on_user_message {
                                        ctx.bash_background().end_wait_mode_session(
                                            &session_for_poll,
                                            &task_id_for_poll,
                                        );
                                    } else {
                                        ctx.bash_background().unregister_foreground_task(
                                            &session_for_poll,
                                            &task_id_for_poll,
                                        );
                                    }
                                    finish_bash_poll_done(
                                        response,
                                        ctx,
                                        &session_for_poll,
                                        &format_context_for_poll,
                                        &mut poll_text_tx,
                                        &mut poll_control_tx,
                                        allow_bg_completions,
                                        BashPollControl::Done,
                                    )
                                }
                                crate::commands::bash_orchestrate::BashStep::Promote => {
                                    // Moving the command to background may write task
                                    // metadata. Do not reserve the reply until that work
                                    // and status formatting finish; the timer can answer meanwhile.
                                    if let Some(tx) = poll_control_tx.take() {
                                        let _ = tx.send(BashPollControl::Promote);
                                    }
                                    Response::success(
                                        request_id_for_poll,
                                        json!({ "subc_bash_step": "promote" }),
                                    )
                                }
                                crate::commands::bash_orchestrate::BashStep::Wait => {
                                    if let Some(tx) = poll_control_tx.take() {
                                        let _ = tx.send(BashPollControl::Wait);
                                    }
                                    Response::success(
                                        request_id_for_poll,
                                        json!({ "subc_bash_step": "wait" }),
                                    )
                                }
                            }
                        })
                    }),
                );
                // The poll may sit queued behind other work on the root's actor;
                // if the module loop answers the call meanwhile, stop waiting.
                let poll_response = tokio::select! {
                    response = await_executor_response(poll_rx, request_id.clone()) => response,
                    _ = claim.module_loop_claimed() => {
                        if let Some(awaited) = &awaited_promotion {
                            awaited.before_reply(&registry, &task_id, None).await;
                        }
                        send_bash_deferred_completion(
                            &completion_tx,
                            &metrics,
                            route,
                            corr,
                            flags,
                            ver,
                            root,
                            request_id,
                            None,
                            false,
                        )
                        .await;
                        break;
                    }
                };
                let _ = send_counted_channel(
                    &poll_touch_tx,
                    &metrics.bash_poll_touch_queued,
                    root.clone(),
                )
                .await;
                match poll_control_rx.await.unwrap_or(BashPollControl::Done) {
                    control @ (BashPollControl::Done | BashPollControl::HandedOff | BashPollControl::AwaitedHandback) => {
                        if !matches!(control, BashPollControl::Done) {
                            metrics.step_order.moved_to_background(route, corr);
                        }
                        let text = poll_text_rx.await.unwrap_or_else(|_| {
                            crate::subc_format::format_response_with_context(
                                "bash",
                                &poll_response,
                                &format_context,
                            )
                        });
                        let result = ToolCallResult {
                            text,
                            response: poll_response,
                        };
                        send_ready_bash_result(
                            &completion_tx,
                            &metrics,
                            route,
                            corr,
                            flags,
                            ver,
                            root,
                            request_id,
                            result,
                            &wait_ctx,
                            &format_context,
                            repeat.clone(),
                            &claim,
                            &task_id,
                            &session_id,
                            log_issuer.as_deref(),
                            awaited_promotion.as_ref().filter(|_| matches!(control, BashPollControl::AwaitedHandback)),
                            reply_budget,
                        )
                        .await;
                        break;
                    }
                    BashPollControl::Abandoned => {
                        if claim.claimed_by_deadline() {
                            break;
                        }
                        send_bash_deferred_completion(
                            &completion_tx,
                            &metrics,
                            route,
                            corr,
                            flags,
                            ver,
                            root,
                            request_id,
                            None,
                            false,
                        )
                        .await;
                        break;
                    }
                    BashPollControl::Promote => {
                        metrics.step_order.moved_to_background(route, corr);
                        let result = submit_bash_promote(
                            &executor,
                            root.clone(),
                            request_id.clone(),
                            task_id.clone(),
                            session_id.clone(),
                            log_issuer.as_deref(),
                            timeout,
                            if door_promotion_wins { door_window_ms } else { wait_window_ms },
                            wait_limit_caller,
                            worker_cap_ms.is_some(),
                            format_context.clone(),
                            detach_on_user_message,
                            awaited_promotion.clone(),
                        )
                        .await;
                        send_ready_bash_result(
                            &completion_tx,
                            &metrics,
                            route,
                            corr,
                            flags,
                            ver,
                            root,
                            request_id,
                            result,
                            &wait_ctx,
                            &format_context,
                            repeat.clone(),
                            &claim,
                            &task_id,
                            &session_id,
                            log_issuer.as_deref(),
                            awaited_promotion.as_ref(),
                            reply_budget,
                        )
                        .await;
                        break;
                    }
                    // Something was due, but the task's state did not allow it
                    // yet. Look again soon.
                    BashPollControl::Wait => end_is_announced = false,
                }
            }
        }
    }
}

async fn submit_bash_promote(
    executor: &Arc<Executor>,
    root: ProjectRootId,
    request_id: String,
    task_id: String,
    session_id: String,
    log_issuer: Option<&str>,
    timeout: Option<u64>,
    wait_window_ms: u64,
    wait_limit_caller: WaitLimitCaller,
    capped_worker_wait: bool,
    format_context: crate::subc_format::FormatContext,
    detach_on_user_message: bool,
    awaited_promotion: Option<AwaitedPromotion>,
) -> ToolCallResult {
    let (text_tx, text_rx) = oneshot::channel::<String>();
    let request_id_for_promote = request_id.clone();
    let task_id_for_promote = task_id.clone();
    let session_for_promote = session_id.clone();
    let promote_log_session = log_ctx::SessionContext::new(session_id.clone(), log_issuer);
    let format_context_for_promote = format_context.clone();
    let promote_rx = executor.submit_async(
        root,
        Lane::Mutating,
        request_id.clone(),
        Box::new(move |ctx| {
            release_wait_registration(
                ctx.bash_background(),
                &session_for_promote,
                &task_id_for_promote,
                detach_on_user_message,
            );
            log_ctx::with_context(Some(promote_log_session), || {
                #[cfg(any(test, feature = "test-timing-hooks"))]
                if let Some(dir) = std::env::var_os("AFT_TEST_SUBC_BASH_PROMOTE_GATE_DIR") {
                    let dir = std::path::PathBuf::from(dir);
                    std::fs::write(dir.join("started"), b"started")
                        .expect("write promotion start marker");
                    let release = dir.join("release");
                    // The fake daemon releases the job only after checking the reply.
                    while !release.exists() && dir.is_dir() {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
                #[cfg(any(test, feature = "test-timing-hooks"))]
                if let Some(delay) = std::env::var("AFT_TEST_SUBC_BASH_PROMOTE_DELAY_MS")
                    .ok()
                    .and_then(|value| value.parse::<u64>().ok())
                {
                    std::thread::sleep(Duration::from_millis(delay));
                }
                #[cfg(any(test, feature = "test-timing-hooks"))]
                let forced = std::env::var_os("AFT_TEST_FORCE_SUBC_BASH_PROMOTE_ERROR");
                #[cfg(not(any(test, feature = "test-timing-hooks")))]
                let forced: Option<std::ffi::OsString> = None;
                let response = if let Some(value) = forced {
                    if value.to_string_lossy() == "panic" {
                        panic!("forced subc bash promote panic");
                    }
                    Response::error(
                        &request_id_for_promote,
                        "execution_failed",
                        "forced subc bash promote failure",
                    )
                } else {
                    if let Some(awaited) = &awaited_promotion {
                        awaited.prepare(ctx.bash_background(), &task_id_for_promote);
                    }
                    crate::commands::bash_orchestrate::promote_bash(
                        ctx,
                        &task_id_for_promote,
                        &session_for_promote,
                        timeout,
                        wait_window_ms,
                        &request_id_for_promote,
                        wait_limit_caller,
                        format_context_for_promote
                            .bash_watch_available
                            .unwrap_or(wait_limit_caller.is_worker()),
                        capped_worker_wait,
                        format_context_for_promote.bash_hint_names,
                    )
                };
                let result = finalized_bash_result(
                    response,
                    ctx,
                    &session_for_promote,
                    &format_context_for_promote,
                    false,
                    None,
                );
                let ToolCallResult { text, response } = result;
                let _ = text_tx.send(text);
                response
            })
        }),
    );
    let response = await_executor_response(promote_rx, request_id).await;
    let text = text_rx.await.unwrap_or_else(|_| {
        crate::subc_format::format_response_with_context("bash", &response, &format_context)
    });
    ToolCallResult { text, response }
}

/// Rechecks a finalized reply against the task's saved input-capture state
/// just before it is sent. A live-task reply for a task whose runner never sent
/// Accepted gets the capture warning; if that task has since finished, the
/// reply is replaced by its saved outcome (see [`carry_finalization`]).
async fn recheck_runon_capture(
    result: ToolCallResult,
    ctx: &AppContext,
    task_id: &str,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
) -> ToolCallResult {
    let announced_live =
        crate::commands::bash_orchestrate::reply_announces_live_task(&result.response);
    let replacement = warn_if_runon_capture_missing(
        ctx.bash_background().clone(),
        task_id.to_owned(),
        session_id.to_owned(),
        copy_response(&result.response),
    )
    .await;
    if announced_live && !crate::commands::bash_orchestrate::reply_announces_live_task(&replacement)
    {
        return carry_finalization(result, replacement, ctx, session_id, format_context).await;
    }
    let mut result = ToolCallResult {
        text: result.text,
        response: replacement,
    };
    sync_input_advice(&mut result.text, &result.response);
    result
}

/// Builds the reply for a task that finished before its runner confirmed input
/// capture, replacing a live-task reply that was already finalized.
///
/// Finalization is not run again: it consumed one-shot items into the earlier
/// reply (background completions drained for the session, cancelled-call
/// notices) and appended the status bar, so a second pass would lose them.
/// Instead, everything the finalizer added after the formatted body, and the
/// completions and gaps it attached to the response, move onto the replacement.
/// The formatted body stays a prefix of the text, which the repeat breaker in
/// `observe_completed_bash_result` relies on. A finished result is acknowledged
/// for the session, as finalization does for a finished reply, so the same
/// outcome is not delivered again as a background completion.
async fn carry_finalization(
    previous: ToolCallResult,
    replacement: Response,
    ctx: &AppContext,
    session_id: &str,
    format_context: &crate::subc_format::FormatContext,
) -> ToolCallResult {
    let previous_body = crate::subc_format::format_response_with_context(
        "bash",
        &previous.response,
        format_context,
    );
    let additions = previous
        .text
        .strip_prefix(&previous_body)
        .unwrap_or_default()
        .trim_start_matches('\n');
    let mut response = replacement;
    if let Some(completions) = previous.response.data.get("bg_completions") {
        response.data["bg_completions"] = completions.clone();
    }
    if previous.response.data.get("complete") == Some(&json!(false)) {
        response.data["complete"] = json!(false);
    }
    if let Some(previous_gaps) = previous.response.data["gaps"].as_array() {
        if !response.data["gaps"].is_array() {
            response.data["gaps"] = json!([]);
        }
        if let Some(gaps) = response.data["gaps"].as_array_mut() {
            for gap in previous_gaps {
                if !gaps.contains(gap) {
                    gaps.push(gap.clone());
                }
            }
        }
    }
    let mut text =
        crate::subc_format::format_response_with_context("bash", &response, format_context);
    if !additions.is_empty() {
        if !text.is_empty() {
            text.push_str(if text.ends_with('\n') { "\n" } else { "\n\n" });
        }
        text.push_str(additions);
    }
    if let Some(task_id) = crate::response_finalize::terminal_bash_task_id(&response) {
        let registry = ctx.bash_background().clone();
        let task_id = task_id.to_owned();
        let session_id = session_id.to_owned();
        let _ = tokio::task::spawn_blocking(move || {
            registry.ack_terminal_result_for_session(&task_id, &session_id)
        })
        .await;
    }
    ToolCallResult { text, response }
}

#[allow(clippy::too_many_arguments)]
async fn send_ready_bash_result(
    completion_tx: &mpsc::Sender<BashDeferredCompletion>,
    metrics: &DispatchPathMetrics,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    result: ToolCallResult,
    ctx: &AppContext,
    format_context: &crate::subc_format::FormatContext,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
    claim: &drain::BashCallClaim,
    task_id: &str,
    session_id: &str,
    log_issuer: Option<&str>,
    awaited_promotion: Option<&AwaitedPromotion>,
    reply_budget: crate::blocking_wait::ReplyBudget,
) {
    // Capture is not a second blocking-call deadline. Inspect it only when the
    // normal wait is ready to answer, and preserve that answer with a warning.
    let result = recheck_runon_capture(result, ctx, task_id, session_id, format_context).await;
    let fatal = response_is_fatal_panic(&result.response);
    if claim.try_claim_for_wait_task() {
        let result = finalize_timed_promotion_reply(
            result,
            ctx.bash_background(),
            awaited_promotion,
            Some(task_id),
            reply_budget,
        )
        .await;
        let result = observe_completed_bash_result(result, ctx, format_context, repeat);
        send_bash_deferred_completion(
            completion_tx,
            metrics,
            route,
            corr,
            flags,
            ver,
            root,
            request_id,
            Some(result),
            fatal,
        )
        .await;
    } else if claim.claimed_by_deadline() && !result.response.success && !fatal {
        // The deadline reply already exposed the task id. Keep a discarded
        // nonfatal executor error visible without answering the request again.
        let error = result
            .response
            .data
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or(&result.text);
        // Runs on the shared subc runtime; tag with the task's session.
        let session = log_ctx::SessionContext::new(session_id.to_owned(), log_issuer);
        log_ctx::with_context(Some(session), || {
            crate::slog_warn!(
                "subc attach: late bash result discarded after handoff task_id={task_id:?} session={session_id:?} error={error:?}"
            );
        });
    } else if claim.claimed_by_module_loop() {
        if let Some(awaited) = awaited_promotion {
            awaited
                .before_reply(ctx.bash_background(), task_id, None)
                .await;
        }
        send_bash_deferred_completion(
            completion_tx,
            metrics,
            route,
            corr,
            flags,
            ver,
            root,
            request_id,
            None,
            fatal,
        )
        .await;
    } else if claim.claimed_by_deadline() && fatal {
        // The deadline already sent a task id and decremented this request's
        // root and route wait counts. A later executor panic must restart the
        // module without sending another tool response or decrementing again.
        let _ = send_counted_channel(
            completion_tx,
            &metrics.bash_deferred_queued,
            BashDeferredCompletion {
                route,
                corr,
                flags,
                ver,
                root,
                request_id,
                result: None,
                fatal: true,
                settles_hold: false,
                held_frame: None,
                display_handoff: None,
            },
        )
        .await;
    }
}

#[cfg(all(test, unix))]
pub(super) async fn committed_startup_reply_for_test(
    awaited: &AwaitedPromotion,
    executor: &Executor,
    root: &ProjectRootId,
    registry: &crate::bash_background::BgTaskRegistry,
    key: &str,
) -> ToolCallResult {
    let response = startup_deadline_response(
        "startup",
        &crate::bash_background::StartupOutcome::Task(key.into()),
        500,
        None,
        false,
        WaitLimitCaller::PluginWorker,
        true,
        BashHintNames::CATALOG,
        executor,
        root,
        &JobCancellation::new(),
        true,
        crate::bash_background::BashStartupStep::SpawnPreparation,
        false,
    );
    let result = bash_result_from_response(response, &Default::default());
    finalize_timed_promotion_reply(result, registry, Some(awaited), None, Instant::now().into())
        .await
}

#[allow(clippy::too_many_arguments)]
async fn send_bash_fast_handoff(
    completion_tx: &mpsc::Sender<BashDeferredCompletion>,
    metrics: &DispatchPathMetrics,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    result: Option<ToolCallResult>,
    registry: &crate::bash_background::BgTaskRegistry,
) {
    let display_handoff = result
        .as_ref()
        .and_then(|result| DisplayHandoff::for_reply(registry, &result.response));
    let _ = send_counted_channel(
        completion_tx,
        &metrics.bash_deferred_queued,
        BashDeferredCompletion {
            route,
            corr,
            flags,
            ver,
            root,
            request_id,
            result,
            display_handoff,
            held_frame: None,
            fatal: false,
            settles_hold: true,
        },
    )
    .await;
}

pub async fn handle_bash_deferred_completion(
    tx: &WriterSender,
    done: BashDeferredCompletion,
    (routes, custody_identity): (
        &HashMap<RouteChannel, RouteIdentity>,
        Option<&RouteIdentity>,
    ),
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let route_id = done.route;
    let held_frame = done.held_frame;
    // A nonterminal completion with no result or fatal error is the program's
    // permission hold. Its final result will settle the same ledger attachment.
    if held_frame.is_none() && !done.settles_hold && !done.fatal && done.result.is_none() {
        let frame = super::consent::held_frame(done.ver, done.route, done.corr, done.flags)?;
        return send_reliable_writer_frame(tx, metrics, frame, "permission hold").await;
    }
    if done.settles_hold {
        super::stop_session::retire_bash_hold(
            done.route,
            done.corr,
            &done.root,
            live_roots,
            route_bash_cancels,
            metrics,
        );
    }

    if let Some(frame) = held_frame {
        // Task-backed holds are already durable before entering this channel.
        return send_reliable_writer_frame(tx, metrics, frame, "running hold").await;
    }
    if let Some(result) = done.result {
        if let Some(identity) = routes.get(&route_id).or(custody_identity) {
            let mut frame = build_tool_response_frame(
                done.ver,
                done.route,
                done.corr,
                done.flags,
                &result,
                identity.reply_policy(),
            )?;
            frame.bash_display_handoff = done.display_handoff;
            send_reliable_writer_frame(tx, metrics, frame, "deferred bash response").await?;
        } else {
            metrics.drop_shell_reply(done.route, done.corr, "unbound");
            log::debug!(
                "subc attach: dropping deferred bash response {} for unbound route {}",
                done.request_id,
                done.route
            );
        }
    } else {
        metrics.drop_shell_reply(done.route, done.corr, "cancelled");
        log::debug!(
            "subc attach: deferred bash wait {} cancelled before delivery on route {}",
            done.request_id,
            done.route
        );
    }

    if done.fatal {
        signal_fatal_teardown(tx, Some(done.route), done.ver, done.corr, shutdown, metrics).await;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bash_denied_untrusted_completion(
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    format_context: crate::subc_format::FormatContext,
) -> BashDeferredCompletion {
    let response = bash_denied_untrusted_response(request_id.clone());
    BashDeferredCompletion {
        route,
        corr,
        flags,
        ver,
        root,
        request_id,
        result: Some(bash_result_from_response(response, &format_context)),
        fatal: false,
        settles_hold: true,
        held_frame: None,
        display_handoff: None,
    }
}

#[allow(clippy::too_many_arguments)]
pub(super) fn bash_authorization_failed_completion(
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    format_context: crate::subc_format::FormatContext,
) -> BashDeferredCompletion {
    let response = Response::error(
        &request_id,
        "database_unavailable",
        super::tool_provider::AUTHORIZATION_FAILURE_MESSAGE,
    );
    BashDeferredCompletion {
        route,
        corr,
        flags,
        ver,
        root,
        request_id,
        result: Some(bash_result_from_response(response, &format_context)),
        fatal: false,
        settles_hold: true,
        held_frame: None,
        display_handoff: None,
    }
}

/// Terminal for a bash call answered early because the module is draining. The
/// command never ran, so the retryable error is safe to retry.
#[allow(clippy::too_many_arguments)]
pub(super) fn bash_module_draining_completion(
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
    format_context: crate::subc_format::FormatContext,
) -> BashDeferredCompletion {
    let response = drain::module_draining_response(&request_id, "bash");
    BashDeferredCompletion {
        route,
        corr,
        flags,
        ver,
        root,
        request_id,
        result: Some(bash_result_from_response(response, &format_context)),
        fatal: false,
        settles_hold: true,
        held_frame: None,
        display_handoff: None,
    }
}

/// Decrements the root's and the route's active bash wait counts that a held
/// bash call took when it filed its permission question, without answering
/// the call: `tool.withdraw` settled it, and the caller sends its
/// `not_started` terminal frame.
pub(super) fn bash_withdrawn_completion(
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    ver: u8,
    root: ProjectRootId,
    request_id: String,
) -> BashDeferredCompletion {
    BashDeferredCompletion {
        route,
        corr,
        flags,
        ver,
        root,
        request_id,
        result: None,
        fatal: false,
        settles_hold: true,
        held_frame: None,
        display_handoff: None,
    }
}

pub(super) fn bash_denied_untrusted_response(request_id: impl Into<String>) -> Response {
    Response::error(
        request_id.into(),
        "bash_denied_untrusted",
        "remote/MCP-facade binds cannot run shell commands",
    )
}

#[cfg(any(test, all(unix, feature = "test-hooks")))]
mod timing_hooks;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
use timing_hooks::BASH_TIMING_FOR_TEST;
#[cfg(any(test, all(unix, feature = "test-hooks")))]
pub(super) use timing_hooks::{with_bash_timing_for_test, BashTimingForTest};

#[cfg(test)]
pub(super) async fn assert_deferred_wait_entrypoint_for_test(
    command: &str,
    release: &std::path::Path,
) {
    grant_path_tests::assert_deferred_wait_entrypoint(command, Some(release)).await;
}

#[cfg(all(test, unix))]
pub(super) use grant_path_tests::{capture_fixture, remote_runon_stub};

#[cfg(test)]
mod grant_path_tests {
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
    use aft_engine::test_bridge::bash_remote::ReplyBudgetTestExt as _;
    #[cfg(not(windows))]
    use aft_engine::test_bridge::bash_remote::SpawnReceiptTestExt as _;
    #[cfg(unix)]
    #[tokio::test]
    async fn bash_progress_reaches_subc_origin_before_command_finishes() {
        use super::*;
        const CHILD: &str = "AFT_TEST_BASH_PROGRESS_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // This case tests progress delivery, not masking of the runner's
            // ambient credentials. Run the test subprocess with a clean environment.
            let isolated = tempfile::tempdir().unwrap();
            let home = isolated.path().join("home");
            let temp = isolated.path().join("tmp");
            for path in [&home, &temp] {
                std::fs::create_dir(path).unwrap();
            }
            let test = concat!(
                module_path!(),
                "::bash_progress_reaches_subc_origin_before_command_finishes"
            );
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test.split_once("::").unwrap().1, "--nocapture"])
                .env_clear()
                .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin")
                .env("HOME", &home)
                .env("TMPDIR", &temp)
                .env("SHELL", "/bin/bash")
                .env(CHILD, "1")
                .current_dir(&home)
                .output()
                .unwrap();
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }

        let (dir, root) = super::super::test_support::test_root("bash-progress");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.storage_dir = Some(dir.path().join("storage"));
        });
        let (progress_tx, mut progress_rx) = mpsc::unbounded_channel();
        ctx.set_progress_sender(Some(Arc::new(Box::new(move |frame| {
            if let crate::protocol::PushFrame::Progress(frame) = frame {
                let _ = progress_tx.send(frame);
            }
        }))));
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (tx, mut rx) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        submit_deferred_bash(
            true,
            &executor,
            &tx,
            &touch,
            &metrics,
            |req, ctx| crate::commands::bash::handle(&req, ctx),
            root,
            dir.path().to_path_buf(),
            "progress-session".into(),
            "progress-request".into(),
            RouteChannel {
                channel: 7,
                epoch: 3,
            },
            1052,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            json!({"command": format!("echo hello; {}", crate::test_gate::gate("release", "sleep 0.1")), "wait": true}),
            crate::subc_format::FormatContext::default(),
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
        let frame = tokio::time::timeout(Duration::from_secs(15), progress_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(frame.request_id, "progress-request");
        assert_eq!(frame.chunk, "hello\n");
        let origin = frame.origin.unwrap();
        assert_eq!((origin.channel, origin.epoch, origin.corr), (7, 3, 1052));
        assert!(
            rx.try_recv().is_err(),
            "terminal reply arrived before releasing the child"
        );
        std::fs::write(dir.path().join("release"), "").unwrap();
        let done = tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(done.response_for_test().success);
    }

    /// The deferred bash dispatch persists the original call's schema pin,
    /// independently of the current catalog or a later polling call.
    #[cfg(unix)]
    #[tokio::test]
    async fn deferred_bash_dispatch_records_the_call_schema_pin() {
        let pin = super::super::tool_views::legacy_pins()
            .find(|pin| pin.starts_with("tp1:bash:"))
            .unwrap()
            .clone();
        let (dir, root) = super::super::test_support::test_root("dispatch-schema-pin");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.storage_dir = Some(dir.path().join("storage"));
        });
        let db = std::sync::Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        ctx.set_db(std::sync::Arc::clone(&db));
        ctx.bash_background()
            .set_db_pool(std::sync::Arc::clone(&db));
        ctx.bash_background()
            .set_harness(crate::harness::Harness::Opencode);
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (tx, mut rx) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        let session = "pin-dispatch-session";
        submit_deferred_bash(
            false,
            &executor,
            &tx,
            &touch,
            &metrics,
            crate::tools_test_support::completed_spawn_for_test,
            root.clone(),
            dir.path().to_path_buf(),
            session.into(),
            "pin-dispatch".into(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            json!({"command": "exit 0", "background": true}),
            crate::subc_format::FormatContext::default(),
            BashWaitCancel {
                run_scope: None,
                keepalive: None,
                speech_seed: None,
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            BindTrust::FirstParty,
            crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
            None,
            None,
            Some(pin.clone()),
            None,
            None,
            false,
            false,
            false,
            false,
            super::remote_policy::RemoteSource::None,
            Instant::now(),
        );
        let done = tokio::time::timeout(Duration::from_secs(15), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        let task_id = response.data["task_id"].as_str().unwrap().to_string();
        let started = Instant::now();
        let stored = loop {
            let conn = db.lock().unwrap();
            let row =
                crate::db::bash_tasks::get_bash_task(&conn, "opencode", session, &task_id).unwrap();
            let settled = row.as_ref().is_some_and(|row| row.status == "completed");
            drop(conn);
            if settled {
                break row.unwrap();
            }
            assert!(
                started.elapsed() < Duration::from_secs(15),
                "pinned task did not settle"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        };
        let persisted: serde_json::Value = serde_json::from_str(&stored.metadata).unwrap();
        assert_eq!(persisted["schema_pin"], pin);
    }

    fn secret_bash_scope_probe(req: RawRequest, _: &AppContext) -> Response {
        use crate::secret::{ApiKeyTarget, SecretScope, SecretVault, UseAnswer};
        struct Vault(std::sync::atomic::AtomicUsize);
        impl SecretVault for Vault {
            fn use_secret(&self, scope: &SecretScope, _: &str, _: &ApiKeyTarget) -> UseAnswer {
                assert_eq!(scope.reference(), "secret-bash");
                self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                UseAnswer::Unavailable
            }
            fn audit(
                &self,
                _: &secret_rules::audit::AuditRecordV1,
            ) -> Result<(), crate::secret::AuditError> {
                Ok(())
            }
        }
        let vault = Vault(std::sync::atomic::AtomicUsize::new(0));
        let decision = super::super::secret_consent::use_current_secret_label(
            &vault,
            "test",
            &ApiKeyTarget {
                scheme: "https".into(),
                host: "x.test".into(),
                port: Some(443),
                path: "/repos/a".into(),
            },
        );
        let super::super::secret_consent::LaunchDecision::Refuse(outcome) = decision else {
            panic!("unavailable vault must refuse");
        };
        Response::error_with_data(
            &req.id,
            outcome.code().unwrap(),
            "scope probe",
            json!({"resolve_calls": vault.0.load(std::sync::atomic::Ordering::SeqCst)}),
        )
    }

    #[tokio::test]
    async fn secret_bash_dedicated_executor_keeps_scope_on_resume_and_clears_it() {
        let (dir, root) = super::super::test_support::test_root("secret-bash-dedicated");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.storage_dir = Some(dir.path().join("storage"));
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let stamp: subc_protocol::scope::ScopeStamp = serde_json::from_value(json!({"owner":{"kind":"reserved","module_id":"prefrontal"},"ref":"secret-bash","kind":"worker","scope_epoch":1,"owner_authorized":true})).unwrap();
        for (stamped, resumed) in [(true, false), (true, true), (false, false)] {
            let (tx, mut rx) = mpsc::channel(8);
            let (touch, _touch_rx) = mpsc::channel(8);
            let submit = || {
                submit_deferred_bash(
                    false,
                    &executor,
                    &tx,
                    &touch,
                    &metrics,
                    secret_bash_scope_probe,
                    root.clone(),
                    root.as_path().into(),
                    "secret-bash".into(),
                    "secret-bash".into(),
                    RouteChannel {
                        channel: 1,
                        epoch: 1,
                    },
                    1,
                    Flags::new(false, Priority::Interactive, false),
                    PROTOCOL_VERSION,
                    json!({"command":"echo '{{ck-secret:test}}'", "scope":{"ref":"forged-head"}}),
                    crate::subc_format::FormatContext::default(),
                    BashWaitCancel {
                        keepalive: None,
                        speech_seed: None,
                        run_scope: None,
                        scope: stamped.then(|| stamp.clone()),
                        late_results: false,
                        ledger_carrier: None,
                        connection: PersistentCancelSignal::new(),
                        route: PersistentCancelSignal::new(),
                        drain: drain::ModuleDrainWindow::default(),
                    },
                    BindTrust::FirstParty,
                    crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
                    None,
                    None,
                    // The secret probe carries no v1 schema pin.
                    None,
                    resumed.then(|| vec![]),
                    None,
                    false,
                    false,
                    false,
                    false,
                    super::remote_policy::RemoteSource::None,
                    Instant::now(),
                )
            };
            if stamped {
                crate::subc::with_secret_identity_for_test(root.as_path(), stamp.clone(), submit);
            } else {
                submit();
            }
            let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let response = done.response_for_test();
            assert_eq!(
                response.data["code"],
                if stamped {
                    "secrets_unavailable"
                } else {
                    "secret_refused"
                }
            );
            assert_eq!(response.data["resolve_calls"], usize::from(stamped));
            assert!(matches!(
                aft_net::secret::call_context::current_call_scopes(),
                Err(crate::secret::Ineligibility::NoScope)
            ));
        }
    }
    #[cfg(unix)]
    static CHANGED_FILES_BUDGET_FOR_TEST: std::sync::Mutex<
        Option<aft_engine::test_bridge::bash_remote::SharedCallDeadline>,
    > = std::sync::Mutex::new(None);

    #[cfg(unix)]
    fn changed_files_budget_running_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let deadline = aft_engine::test_bridge::bash_remote::changed_files_deadline_for_spawn()
            .expect("reply deadline bound before dispatch");
        assert!(deadline.lock().unwrap().is_some());
        *CHANGED_FILES_BUDGET_FOR_TEST.lock().unwrap() = Some(deadline);
        slow_running_write_stub(req, ctx)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn changed_files_budget_clears_at_startup_handoff_before_spawn_finishes() {
        let received_at = Instant::now();
        let (dir, root) = super::super::test_support::test_root("bash-changed-files-budget");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.foreground_wait_window_ms = 500;
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(dir.path().join("storage"));
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.experimental_bash_rewrite = false;
            config.bash.changed_files = crate::config::BashChangedFiles::List;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let mut timing = BashTimingForTest::new(received_at);
        Arc::get_mut(&mut timing).unwrap().dispatch = Some(changed_files_budget_running_stub);
        let rx = with_bash_timing_for_test(Some(timing.clone()), || {
            deadline_test_call_owned(
                &executor,
                &root,
                controlled_startup_dispatch,
                json!({"command":"printf ran > started-command", "timeout":60000}),
                received_at,
                false,
            )
        });
        let mut startup = ControlledStartup {
            call: StartupCall { dir, ctx, rx },
            timing,
        };
        let done = startup.reply_at_checkpoint().await;
        assert!(
            done.response_for_test().success,
            "{:?}",
            done.response_for_test()
        );
        let state = CHANGED_FILES_BUDGET_FOR_TEST
            .lock()
            .unwrap()
            .take()
            .expect("capture budget observed");
        assert!(
            state.lock().unwrap().is_none(),
            "handoff releases the reply budget before the executor finishes"
        );
        startup.finish().await;
    }
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use serde_json::json;
    use tokio::sync::{mpsc, oneshot};

    use super::*;

    #[cfg(unix)]
    #[tokio::test]
    async fn quick_terminal_spawn_replies_are_complete() {
        for (background, pty, server_completion) in [
            (true, false, false),
            (false, true, false),
            (false, false, false),
            (true, false, true),
        ] {
            let (dir, root) = super::super::test_support::test_root("quick-terminal-subc");
            let ctx = super::super::test_support::test_ctx();
            ctx.update_config(|config| {
                config.project_root = Some(dir.path().into());
                config.storage_dir = Some(dir.path().join("storage"));
                config.sandbox.profile.head = crate::config::SandboxMode::Off;
            });
            let executor = Arc::new(Executor::new());
            executor.register_actor(root.clone(), ctx);
            let metrics = Arc::new(DispatchPathMetrics::new());
            let (tx, mut rx) = mpsc::channel(8);
            let (touch, _touch_rx) = mpsc::channel(8);
            submit_deferred_bash(
                false,
                &executor,
                &tx,
                &touch,
                &metrics,
                crate::tools_test_support::completed_spawn_for_test,
                root.clone(),
                root.as_path().into(),
                "quick-terminal-session".into(),
                "quick-terminal".into(),
                RouteChannel {
                    channel: 1,
                    epoch: 1,
                },
                1,
                Flags::new(false, Priority::Interactive, false),
                PROTOCOL_VERSION,
                json!({"command": "printf 'quick-output\\n'; exit 7", "background": background, "pty": pty}),
                crate::subc_format::FormatContext::default(),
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
                server_completion,
                super::remote_policy::RemoteSource::None,
                Instant::now(),
            );
            let done = tokio::time::timeout(Duration::from_secs(15), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let response = done.response_for_test();
            assert!(response.success, "{response:?}");
            assert_eq!(response.data["status"], "failed");
            let task_id = response.data["task_id"].as_str().unwrap();
            let text = done.text_for_test().unwrap();
            assert!(text.contains(task_id), "reply must name its task: {text:?}");
            if (background || pty) && !server_completion {
                assert!(
                    text.contains(
                        &crate::commands::bash_orchestrate::format_background_launch(
                            task_id,
                            pty,
                            false,
                            false,
                            BashHintNames::CATALOG,
                        )
                    ),
                    "launch must include task guidance: {text}"
                );
            } else {
                assert!(text.contains("quick-output"), "{text}");
                assert!(text.contains("[exit code: 7]"), "{text}");
                assert_eq!(response.data["exit_code"], 7);
            }
        }
    }

    #[test]
    fn late_nonfatal_bash_error_after_handoff_logs_identity_without_another_reply() {
        let (_dir, root) = super::super::test_support::test_root("late-nonfatal-log");
        let ctx = super::super::test_support::test_ctx();
        let claim = drain::BashCallClaim::default();
        assert!(claim.claim_for_deadline_handoff());
        let (tx, mut rx) = mpsc::channel(1);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (_, lines) = crate::logging::capture_log_lines(|| {
            runtime.block_on(send_ready_bash_result(
                &tx,
                &DispatchPathMetrics::new(),
                RouteChannel {
                    channel: 1,
                    epoch: 1,
                },
                116,
                Flags::new(false, Priority::Interactive, false),
                PROTOCOL_VERSION,
                root,
                "late-error".into(),
                ToolCallResult {
                    text: "late error".into(),
                    response: Response::error(
                        "late-error",
                        "execution_failed",
                        "late failure\nsecond line",
                    ),
                },
                &ctx,
                &crate::subc_format::FormatContext::default(),
                None,
                &claim,
                "late-task",
                "late-session",
                None,
                None,
                Instant::now().into(),
            ))
        });
        assert_eq!(lines.len(), 1, "one canonical warning: {lines:?}");
        let line = &lines[0];
        assert!(
            line.contains("late bash result discarded after handoff"),
            "{line}"
        );
        assert!(line.contains("task_id=\"late-task\""), "{line}");
        assert!(line.contains("session=\"late-session\""), "{line}");
        assert!(
            line.contains("error=\"late failure\\nsecond line\""),
            "{line}"
        );
        assert!(!line.contains('\n'), "warning must fit one line: {line:?}");
        assert!(
            rx.try_recv().is_err(),
            "handoff already answered and settled the request"
        );
    }

    #[test]
    fn failed_background_handoff_logs_identity_and_keeps_status_observable() {
        use aft_engine::test_bridge::bash_remote::{with_task_io_fault, TaskIoFault};

        let (dir, _root) = super::super::test_support::test_root("detach-failure-log");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.storage_dir = Some(dir.path().join("storage"));
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let marker = dir.path().join("started");
        let release = dir.path().join("release");
        let _release_guard = DeferredWaitReleaseGuard(vec![release.clone()]);
        let marker_path = marker.to_string_lossy().replace('\\', "/");
        let release_path = release.to_string_lossy().replace('\\', "/");
        let command = format!(
            "printf started > '{marker_path}'; {}; printf 'handoff-finished\\n'",
            crate::test_gate::gate_exists(&format!("'{release_path}'"), "sleep 0.02")
        );
        let session = "detach-log-session";
        let request = RawRequest {
            id: "detach-log".into(),
            command: "bash".into(),
            lsp_hints: None,
            session_id: Some(session.into()),
            params: json!({ "command": command, "timeout": 60000 }),
        };
        let spawned = running_bash_stub(request, &ctx);
        assert!(spawned.success, "{spawned:?}");
        let task_id = spawned.data["task_id"].as_str().unwrap().to_string();
        let started_by = Instant::now() + Duration::from_secs(30);
        while !marker.exists() {
            assert!(
                Instant::now() < started_by,
                "foreground command must actually start"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let registry = ctx.bash_background();
        registry.register_foreground_task(session, &task_id);
        let target = drain::BashDetachTarget {
            reply_cache: registry.drain_reply_cache(&task_id, session),
            run_scoped: false,
            task_id: task_id.clone(),
            session_id: session.into(),
            wait_mode: false,
            worker_session: false,
            server_completion: false,
            late_results: false,
            registry: registry.clone(),
            request_id: "detach-log".into(),
            ver: PROTOCOL_VERSION,
            flags: Flags::new(false, Priority::Interactive, false),
            format_context: crate::subc_format::FormatContext::default(),
        };
        let (_, lines) = crate::logging::capture_log_lines(|| {
            with_task_io_fault(TaskIoFault::RunningEnospc, || {
                detach_held_bash_sync(target, false)
            })
        });
        let warnings: Vec<_> = lines
            .iter()
            .filter(|line| line.contains("bash background handoff failed"))
            .collect();
        assert_eq!(warnings.len(), 1, "one handoff warning: {lines:?}");
        let line = warnings[0];
        assert!(line.contains(&format!("task_id={task_id:?}")), "{line}");
        assert!(line.contains("session=\"detach-log-session\""), "{line}");
        assert!(
            line.contains("error=\"failed to promote background task:"),
            "{line}"
        );
        assert!(!line.contains('\n'), "warning must fit one line: {line:?}");

        // A failed metadata write must not destroy the task id that the caller
        // already received. Exercise the same status handler the caller can use.
        let status_request = RawRequest {
            id: "status-after-detach-error".into(),
            command: "bash_status".into(),
            lsp_hints: None,
            session_id: Some(session.into()),
            params: json!({ "task_id": task_id }),
        };
        let running = crate::commands::bash_status::handle(&status_request, &ctx);
        assert!(running.success, "{running:?}");
        assert_eq!(running.data["status"], "running", "{running:?}");
        std::fs::write(&release, b"release").unwrap();
        let completed_by = Instant::now() + Duration::from_secs(30);
        let completed = loop {
            let status = crate::commands::bash_status::handle(&status_request, &ctx);
            assert!(status.success, "{status:?}");
            if status.data["status"] == "completed" {
                break status;
            }
            assert!(
                Instant::now() < completed_by,
                "command must finish after release: {status:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(completed.data["exit_code"], 0, "{completed:?}");
        let task = registry.test_task(&task_id).unwrap();
        let state = task.test_state().lock().unwrap();
        let notify = state.metadata().notify_on_completion;
        let delivered = state.metadata().completion_delivered;
        drop(state);
        let notices = registry.drain_completions().len();
        eprintln!("failed-detach observation: running_status={} terminal_status={} exit_code={} notify_on_completion={notify} completion_delivered={delivered} completion_notices={notices}",
            running.data["status"], completed.data["status"], completed.data["exit_code"]);
    }

    #[tokio::test]
    async fn late_promotion_fatal_signals_teardown_without_settling_hold_twice() {
        let (_dir, root) = super::super::test_support::test_root("late-promotion-fatal");
        let ctx = super::super::test_support::test_ctx();
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        let metrics = DispatchPathMetrics::new();
        let claim = drain::BashCallClaim::default();
        assert!(claim.claim_for_deadline_handoff());
        let (completion_tx, mut completion_rx) = mpsc::channel(1);
        send_ready_bash_result(
            &completion_tx,
            &metrics,
            route,
            116,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            root.clone(),
            "late-panic".into(),
            ToolCallResult {
                text: "forced panic".into(),
                response: Response::error("late-panic", "actor_fatal", "forced panic"),
            },
            &ctx,
            &crate::subc_format::FormatContext::default(),
            None,
            &claim,
            "late-task",
            "late-session",
            None,
            None,
            Instant::now().into(),
        )
        .await;
        let done = tokio::time::timeout(Duration::from_secs(30), completion_rx.recv())
            .await
            .expect("late fatal must still reach the completion queue")
            .expect("late fatal observation");
        assert!(done.fatal);
        assert!(done.result.is_none(), "handoff already answered the caller");
        assert!(!done.settles_hold, "handoff already settled its accounting");

        let mut meta = RootMeta::new(Instant::now());
        meta.active_bash_waits = 1;
        let mut roots = HashMap::from([(root.clone(), meta)]);
        let mut cancels = HashMap::from([(
            route,
            RouteBashCancel {
                token: PersistentCancelSignal::new(),
                active_waits: 1,
            },
        )]);
        metrics.held_bash_calls.insert(route, 117);
        let (tx, mut rx) = mpsc::channel::<WriterFrame>(2);
        let shutdown = Arc::new(Notify::new());
        handle_bash_deferred_completion(
            &tx,
            done,
            (&HashMap::new(), None),
            &mut roots,
            &mut cancels,
            &shutdown,
            &metrics,
        )
        .await
        .unwrap();
        assert_eq!(
            roots[&root].active_bash_waits, 1,
            "retain the sibling's hold"
        );
        assert_eq!(
            cancels[&route].active_waits, 1,
            "retain the sibling's cancellation entry"
        );
        assert!(metrics.held_bash_calls.request_cancel(route, 117));
        for channel in [1, 0] {
            let frame = rx.recv().await.expect("fatal goodbye").frame;
            assert_eq!(frame.header.ty, FrameType::Goodbye);
            assert_eq!(frame.header.channel, channel);
        }
        assert!(rx.try_recv().is_err(), "no second tool response");
        tokio::time::timeout(Duration::from_secs(30), shutdown.notified())
            .await
            .expect("fatal shutdown");
    }

    #[test]
    fn foreground_background_and_pty_share_submit_deferred_spawn_path() {
        let source = include_str!("bash.rs");
        let submit = source
            .split("fn submit_admitted_bash")
            .nth(1)
            .and_then(|source| source.split("async fn run_deferred_bash_wait").next())
            .expect("submit_admitted_bash source");
        assert_eq!(
            submit.matches("dispatch(raw_req, ctx)").count(),
            1,
            "all bash modes must use the same authenticated dispatch"
        );
        let dispatch = submit.find("dispatch(raw_req, ctx)").unwrap();
        let mode_branch = submit
            .find("if launch_answers_now && (is_pty || settings.background)")
            .expect("background/PTY branch");
        let foreground_wait = submit
            .find("select_foreground_wait_window_ms")
            .expect("foreground branch");
        assert!(dispatch < mode_branch && mode_branch < foreground_wait);
        assert!(submit.contains("with_authenticated_principal"));
    }

    pub(super) fn running_bash_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let raw_params = req
            .params
            .get("params")
            .cloned()
            .unwrap_or_else(|| req.params.clone());
        let command = raw_params
            .get("command")
            .and_then(Value::as_str)
            .unwrap_or("sleep 1");
        aft_engine::test_bridge::bash_remote::bash_background::spawn(
            &req.id,
            req.session(),
            command,
            crate::bash_background::BashShell::Bash,
            std::path::PathBuf::from("/bin/bash"),
            None,
            None,
            crate::bash_background::HardKill::from_timeout_ms(
                raw_params.get("timeout").and_then(Value::as_u64),
            ),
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
        )
    }

    // The deferred result is only useful after spawn; publish its task id so
    // the test can wait for the corresponding registry transition.
    static PENDING_MESSAGE_TASK_ID_TX: std::sync::LazyLock<
        std::sync::Mutex<Option<oneshot::Sender<String>>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(None));

    fn running_bash_stub_with_task_id(req: RawRequest, ctx: &AppContext) -> Response {
        let response = running_bash_stub(req, ctx);
        if let Some(sender) = PENDING_MESSAGE_TASK_ID_TX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
        {
            let task_id = response
                .data
                .get("task_id")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            let _ = sender.send(task_id);
        }
        response
    }

    fn observe_worker_jail(req: RawRequest, _ctx: &AppContext) -> Response {
        Response::error_with_data(
            &req.id,
            "worker_jail_observation",
            "test dispatch observes the shell policy without spawning",
            json!({"worker_jail": crate::sandbox_spawn::worker_jail_active()}),
        )
    }

    fn observe_ledger_identity(req: RawRequest, _ctx: &AppContext) -> Response {
        Response::error_with_data(
            &req.id,
            "ledger_identity_observation",
            "test dispatch observes the ledger identity a task would record",
            json!({
                "task_requester": aft_engine::test_bridge::bash_remote::call_key_for_new_task("task").requester,
                "ledger_carrier": aft_engine::test_bridge::bash_remote::bash_background::registry::ledger_spawn_for_test()
                    .map(|key| key.carrier),
            }),
        )
    }

    /// A codemode program's shell call spawns with its head agent's
    /// principal, but its task and its call-ledger row both name the run
    /// route's carrier, so the run route's late_results finds the result.
    #[tokio::test]
    async fn run_shell_task_and_ledger_row_name_the_run_route_carrier() {
        let (_dir, root) = super::super::test_support::test_root("run-shell-carrier");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), super::super::test_support::test_ctx());
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (tx, mut rx) = mpsc::channel(8);
        let (touch, _touch_rx) = mpsc::channel(8);
        submit_deferred_bash(
            false,
            &executor,
            &tx,
            &touch,
            &metrics,
            observe_ledger_identity,
            root.clone(),
            root.as_path().into(),
            "head-session".into(),
            "run-shell-carrier".into(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            json!({"command":"echo test","timeout":5000}),
            crate::subc_format::FormatContext::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: None,
                late_results: true,
                ledger_carrier: Some("reserved:basal".into()),
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            BindTrust::FirstParty,
            crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
                trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
                route_channel: 7,
                route_epoch: 1,
                project_root: root.as_path().into(),
                harness: "opencode".into(),
                session_id: "head-session".into(),
                principal_id: Some("direct".into()),
            },
            None,
            Some("program-shell".into()),
            None,
            None,
            None,
            false,
            false,
            false,
            true,
            super::remote_policy::RemoteSource::None,
            Instant::now(),
        );
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert_eq!(response.data["code"], "ledger_identity_observation");
        assert_eq!(response.data["task_requester"], "reserved:basal");
        assert_eq!(response.data["ledger_carrier"], "reserved:basal");
    }

    #[tokio::test]
    async fn consent_routing_does_not_choose_worker_shell_confinement() {
        for worker_jail in [false, true] {
            let (_dir, root) = super::super::test_support::test_root("consent-shell-policy");
            let executor = Arc::new(Executor::new());
            executor.register_actor(root.clone(), super::super::test_support::test_ctx());
            let metrics = Arc::new(DispatchPathMetrics::new());
            let (tx, mut rx) = mpsc::channel(8);
            let (touch, _touch_rx) = mpsc::channel(8);
            {
                let _route = crate::access_policy::ask_route_guard(Some(
                    crate::access_policy::AskRoute::Consent {
                        once: Vec::new(),
                        launch: None,
                    },
                ));
                submit_deferred_bash(
                    false,
                    &executor,
                    &tx,
                    &touch,
                    &metrics,
                    observe_worker_jail,
                    root.clone(),
                    root.as_path().into(),
                    "consent-shell".into(),
                    "jail-observation".into(),
                    RouteChannel {
                        channel: 1,
                        epoch: 1,
                    },
                    1,
                    Flags::new(false, Priority::Interactive, false),
                    PROTOCOL_VERSION,
                    json!({"command":"echo test","timeout":5000}),
                    crate::subc_format::FormatContext::default(),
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
                    BindTrust::FirstParty,
                    crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
                    None,
                    None,
                    None,
                    None,
                    None,
                    false,
                    false,
                    worker_jail,
                    true,
                    super::remote_policy::RemoteSource::None,
                    Instant::now(),
                );
            }
            let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let response = done.response_for_test();
            assert_eq!(response.data["code"], "worker_jail_observation");
            assert_eq!(
                response.data["worker_jail"],
                json!(worker_jail),
                "heads ask without confinement; workers still require it"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn scope_confirmation_kills_a_task_registered_after_its_snapshot() {
        let (_dir, root) = super::super::test_support::test_root("late-scope-registration");
        let ctx = super::super::test_support::test_ctx();
        let registry = ctx.bash_background().clone();
        let scope = subc_protocol::scope::ScopeStamp::new(
            Principal::Reserved {
                module_id: "owner".into(),
            },
            "scope",
            1,
            subc_protocol::scope::ScopeKind::Head,
        )
        .with_owner_authorized(true);
        registry.kill_scope(&scope);
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (completion_tx, mut completion_rx) = mpsc::channel(8);
        let (touch_tx, _touch_rx) = mpsc::channel(8);
        submit_deferred_bash(
            false,
            &executor,
            &completion_tx,
            &touch_tx,
            &metrics,
            running_bash_stub,
            root.clone(),
            root.as_path().into(),
            "late-session".into(),
            "late-call".into(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            json!({"command":"sleep 2","timeout":10000,"foreground_orchestrate":true,"block_to_completion":true}),
            crate::subc_format::FormatContext::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: None,
                scope: Some(scope),
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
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
            true,
            super::remote_policy::RemoteSource::None,
            Instant::now(),
        );
        let completion = tokio::time::timeout(Duration::from_secs(30), completion_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = completion.response_for_test();
        assert_eq!(response.data["status"], "killed", "{response:?}");
        let task = response.data["task_id"].as_str().unwrap();
        assert_eq!(
            registry
                .status(task, "late-session", None, None, 0)
                .unwrap()
                .info
                .status_reason
                .as_deref(),
            Some(crate::bash_background::registry::SCOPE_REVOKED_REASON)
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn v1_server_completion_holds_foreground_and_background_launches() {
        let ctx = super::super::test_support::test_ctx();
        let registry = ctx.bash_background().clone();
        let target = drain::BashDetachTarget {
            reply_cache: registry.drain_reply_cache("bash-00000000000000aa", "session"),
            run_scoped: false,
            task_id: "bash-00000000000000aa".into(),
            session_id: "session".into(),
            wait_mode: false,
            worker_session: false,
            server_completion: true,
            late_results: false,
            registry,
            request_id: "request".into(),
            ver: PROTOCOL_VERSION,
            flags: Flags::new(false, Priority::Interactive, false),
            format_context: Default::default(),
        };
        let detached = handoff::build_detached_frame(&target, 1, 1, 1).unwrap();
        assert_eq!(detached.header.ty, FrameType::Error);
        let detached: Value = serde_json::from_slice(&detached.body).unwrap();
        assert_eq!(detached["code"], "detached");
        assert_eq!(
            detached["message"],
            "call detached; command still running in the background as bash-00000000000000aa. A completion reminder will be delivered automatically; use bash_status({ taskId: \"bash-00000000000000aa\" }) to inspect output or bash_kill({ taskId: \"bash-00000000000000aa\" }) to terminate.\nDetached because AFT is restarting.\nThis task has no kill deadline."
        );
        assert_eq!(
            detached["detail"],
            json!({"task_id":"bash-00000000000000aa","late_results":false})
        );
        for background in [false, true] {
            let (_dir, root) = super::super::test_support::test_root("v1-shell-completion");
            let ctx = super::super::test_support::test_ctx();
            ctx.update_config(|config| config.foreground_wait_window_ms = 10);
            let executor = Arc::new(Executor::new());
            executor.register_actor(root.clone(), ctx);
            let metrics = Arc::new(DispatchPathMetrics::new());
            let (completion_tx, mut completion_rx) = mpsc::channel(8);
            let (touch_tx, _touch_rx) = mpsc::channel(8);
            let started = Instant::now();
            submit_deferred_bash(
                false,
                &executor,
                &completion_tx,
                &touch_tx,
                &metrics,
                running_bash_stub,
                root.clone(),
                root.as_path().into(),
                "v1-session".into(),
                "v1-shell".into(),
                RouteChannel {
                    channel: 1,
                    epoch: 1,
                },
                1,
                Flags::new(false, Priority::Interactive, false),
                PROTOCOL_VERSION,
                json!({"command":"sleep 0.2", "timeout":5000,"background":background,"foreground_orchestrate":true,"block_to_completion":true}),
                crate::subc_format::FormatContext::default(),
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
                true,
                super::remote_policy::RemoteSource::None,
                Instant::now(),
            );
            let completion = tokio::time::timeout(Duration::from_secs(5), completion_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                started.elapsed() >= Duration::from_millis(100),
                "returned before command completion"
            );
            let response = completion.response_for_test();
            assert_ne!(
                response.data.get("status").and_then(Value::as_str),
                Some("running")
            );
            assert!(
                tokio::time::timeout(Duration::from_millis(100), completion_rx.recv())
                    .await
                    .is_err()
            );
        }
    }

    struct DeferredWaitReleaseGuard(Vec<std::path::PathBuf>);

    fn deadline_test_call(
        executor: &Arc<Executor>,
        root: &ProjectRootId,
        dispatch: DispatchFn,
        arguments: Value,
    ) -> mpsc::Receiver<BashDeferredCompletion> {
        deadline_test_call_received(executor, root, dispatch, arguments, Instant::now())
    }

    fn pending_message_command() -> &'static str {
        // The Windows fixture uses an executable available in Git Bash, PowerShell, and cmd.
        if cfg!(windows) {
            "ping -n 2 127.0.0.1"
        } else {
            "sleep 1"
        }
    }

    #[tokio::test]
    async fn pending_message_detach_preserves_subc_wait_mode_eligibility() {
        const HANG_GUARD: Duration = Duration::from_secs(60);
        for wait in [true, false] {
            let (_dir, root) = super::super::test_support::test_root("pending-bash-message");
            let ctx = super::super::test_support::test_ctx();
            let registry = ctx.bash_background().clone();
            registry.request_wait_mode_detach("deadline-session");
            let executor = Arc::new(Executor::new());
            executor.register_actor(root.clone(), ctx);
            let (task_id_tx, task_id_rx) = oneshot::channel();
            *PENDING_MESSAGE_TASK_ID_TX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(task_id_tx);
            let mut arguments = json!({"command": pending_message_command(), "timeout": 10_000});
            if wait {
                arguments["wait"] = json!(true);
            }
            let mut replies =
                deadline_test_call(&executor, &root, running_bash_stub_with_task_id, arguments);
            let task_id = tokio::time::timeout(HANG_GUARD, task_id_rx)
                .await
                .expect("bash stub did not publish the spawned task id")
                .expect("bash stub dropped the task id sender");
            assert!(!task_id.is_empty(), "bash stub did not start a task");
            if wait {
                tokio::time::timeout(HANG_GUARD, async {
                    while !registry.wait_mode_detach_pending("deadline-session")
                        && replies.is_empty()
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("pending detach was neither attached to the wait nor answered");
            } else {
                tokio::time::timeout(HANG_GUARD, async {
                    while !registry.is_task_terminal(&task_id) {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("bash task did not reach a terminal state");
            }
            let completion = tokio::time::timeout(HANG_GUARD, replies.recv())
                .await
                .expect("deferred bash response did not follow the task state transition")
                .unwrap();
            let response = completion.result.unwrap().response;
            if let Some(task_id) = response.data["task_id"].as_str() {
                let _ = registry.kill(task_id, "deadline-session");
            }
            assert!(response.success, "{response:?}");
            assert_eq!(
                response
                    .data
                    .to_string()
                    .contains("Detached because a message arrived"),
                wait,
                "{response:?}"
            );
            if !wait {
                assert_eq!(response.data["status"], "completed", "{response:?}");
                assert_eq!(response.data["exit_code"], 0, "{response:?}");
            }
        }
    }

    fn deadline_test_call_received(
        executor: &Arc<Executor>,
        root: &ProjectRootId,
        dispatch: DispatchFn,
        arguments: Value,
        received_at: Instant,
    ) -> mpsc::Receiver<BashDeferredCompletion> {
        deadline_test_call_owned(executor, root, dispatch, arguments, received_at, false)
    }

    fn deadline_test_call_owned(
        executor: &Arc<Executor>,
        root: &ProjectRootId,
        dispatch: DispatchFn,
        arguments: Value,
        received_at: impl Into<crate::blocking_wait::ReplyBudget>,
        server_completion: bool,
    ) -> mpsc::Receiver<BashDeferredCompletion> {
        let metrics = Arc::new(DispatchPathMetrics::new());
        deadline_test_call_controlled(
            executor,
            root,
            dispatch,
            arguments,
            received_at,
            server_completion,
            false,
            metrics,
            deadline_test_cancel(),
        )
    }

    fn deadline_test_cancel() -> BashWaitCancel {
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

    #[allow(clippy::too_many_arguments)]
    fn deadline_test_call_controlled(
        executor: &Arc<Executor>,
        root: &ProjectRootId,
        dispatch: DispatchFn,
        arguments: Value,
        received_at: impl Into<crate::blocking_wait::ReplyBudget>,
        server_completion: bool,
        worker_session: bool,
        metrics: Arc<DispatchPathMetrics>,
        cancel: BashWaitCancel,
    ) -> mpsc::Receiver<BashDeferredCompletion> {
        let (tx, rx) = mpsc::channel(8);
        let (touch_tx, _) = mpsc::channel(8);
        let repeat = crate::run_tool_call::RepeatObservation::for_agent_call(
            "deadline-session",
            "bash",
            &arguments,
            false,
            false,
            false,
        );
        submit_deferred_bash(
            false,
            executor,
            &tx,
            &touch_tx,
            &metrics,
            dispatch,
            root.clone(),
            root.as_path().into(),
            "deadline-session".into(),
            "deadline-call".into(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Interactive, false),
            PROTOCOL_VERSION,
            arguments,
            crate::subc_format::FormatContext::default(),
            cancel,
            BindTrust::FirstParty,
            crate::sandbox_spawn::AuthenticatedPrincipal::FirstParty,
            None,
            None,
            None,
            None,
            repeat,
            worker_session,
            false,
            false,
            server_completion,
            super::remote_policy::RemoteSource::None,
            received_at,
        );
        rx
    }

    #[cfg(unix)]
    #[test]
    fn blocking_bash_hands_back_before_client_deadline() {
        fn held_running_stub(req: RawRequest, ctx: &AppContext) -> Response {
            let response = gated_running_stub(req, ctx);
            let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
            BashTimingForTest::wait(&timing.result, "spawn result");
            response
        }

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .start_paused(true)
            .max_blocking_threads(1)
            .build()
            .unwrap()
            .block_on(async {
                for mode in ["wait", "block_to_completion"] {
                    let (_dir, root) =
                        super::super::test_support::test_root("bash-client-deadline");
                    let ctx = super::super::test_support::test_ctx();
                    let executor = Arc::new(Executor::new());
                    executor.register_actor(root.clone(), ctx.clone());
                    let started = tokio::time::Instant::now();
                    let mut timing = BashTimingForTest::new(started.into_std());
                    Arc::get_mut(&mut timing).unwrap().reply_uses_clock = true;
                    BashTimingForTest::release(&timing.admission);
                    let budget = crate::blocking_wait::ReplyBudget::new(
                        started.into_std(),
                        Some((started + Duration::from_secs(3)).into_std()),
                    ).with_runtime_clock();
                    let mut args = json!({"command":"sleep 10","timeout":10000});
                    args[mode] = json!(true);
                    let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
                        deadline_test_call_owned(
                            &executor,
                            &root,
                            held_running_stub,
                            args,
                            budget,
                            false,
                        )
                    });
                    tokio::select! {
                        biased;
                        done = rx.recv() => panic!("{mode}: answered before registration: {:?}", done.map(|done| copy_response(done.response_for_test()))),
                        _ = timing.committed.notified() => {},
                    }

                    // Keep ordinary task observation off the blocking pool so only the
                    // Tokio reply-deadline timer can hand back the still-running task.
                    // Prevent polling the child before the blocker below holds
                    // the only pool thread: held_running_stub delays returning
                    // the task id until timing.result is released.
                    let (occupied_tx, occupied_rx) = std::sync::mpsc::channel();
                    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
                    let blocker = tokio::task::spawn_blocking(move || {
                        occupied_tx.send(()).unwrap();
                        let _ = release_rx.recv();
                    });
                    occupied_rx.recv().unwrap();
                    // Startup bookkeeping consumes the receipt-relative budget
                    // before the reply watchdog is armed, too.
                    tokio::time::advance(Duration::from_millis(100)).await;
                    BashTimingForTest::release(&timing.result);
                    tokio::select! {
                        biased;
                        done = rx.recv() => panic!("{mode}: answered before reply watchdog: {:?}", done.map(|done| copy_response(done.response_for_test()))),
                        _ = timing.reply.armed.notified() => {},
                    }
                    let armed_at = tokio::time::Instant::now();
                    timing.reply.fire.notify_one();
                    // Earlier calls can leave observation timers alive while
                    // executor startup awaits. Paused Tokio may advance to
                    // those timers, so target the receipt's absolute boundary
                    // rather than adding another full interval after arming.
                    let before_deadline = started + Duration::from_millis(1499);
                    assert!(armed_at < before_deadline);
                    tokio::time::advance(before_deadline - armed_at).await;
                    let early_reply = rx.try_recv();
                    assert!(matches!(
                        &early_reply,
                        Err(mpsc::error::TryRecvError::Empty)
                    ), "{mode}: reply before deadline; armed after {:?}, now {:?}: {:?}",
                        armed_at - started,
                        tokio::time::Instant::now() - started,
                        early_reply.map(|done| copy_response(done.response_for_test())));

                    let cutoff = started + Duration::from_millis(2500);
                    // A running blocking job inhibits Tokio's automatic clock
                    // advancement, so drive the clock while it holds the pool.
                    let done = loop {
                        if let Ok(done) = rx.try_recv() {
                            break done;
                        }
                        assert!(
                            tokio::time::Instant::now() < cutoff,
                            "{mode}: blocking bash must hand back before transport expiry"
                        );
                        tokio::time::advance(Duration::from_millis(1)).await;
                        tokio::task::yield_now().await;
                    };
                    let replied_at = tokio::time::Instant::now();
                    drop(release_tx);
                    blocker.await.unwrap();
                    let response = done.response_for_test();
                    let task = response.data["task_id"].as_str().expect("running task id");

                    // Cleanup can outlive the client's deadline without making a timely
                    // reply late. Measure receipt, not synchronous process termination.
                    tokio::time::advance(Duration::from_secs(3)).await;
                    let _ = ctx.bash_background().kill(task, "deadline-session");
                    assert!(response.success, "{response:?}");
                    assert_eq!(response.data["status"], "running", "{response:?}");
                    assert!(
                        replied_at < cutoff,
                        "{mode}: reply arrived after safety cutoff: {:?}",
                        replied_at - started
                    );
                }
            });
    }

    #[tokio::test]
    async fn bash_deadline_counts_reader_queue_time_from_receipt() {
        let (_dir, root) = super::super::test_support::test_root("bash-receipt-clock");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| config.foreground_wait_window_ms = 2000);
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let mut rx = deadline_test_call_received(
            &executor,
            &root,
            slow_start_stub,
            json!({"command":"sleep 3", "timeout":60000}),
            Instant::now() - Duration::from_secs(3),
        );
        let done = tokio::time::timeout(Duration::from_millis(150), rx.recv())
            .await
            .expect("time spent in the reader queue is part of startup's reply budget")
            .unwrap();
        assert_eq!(done.response_for_test().data["code"], "bash_start_deadline");
    }

    #[tokio::test]
    async fn remote_timeout_metadata_cannot_hold_capped_bash_past_promotion() {
        use aft_engine::test_bridge::bash_remote::remote_support::accepted_task_past_runner_timeout_for_test;

        fn dispatch_registered_task(req: RawRequest, _: &AppContext) -> Response {
            Response::success(
                req.id,
                json!({"task_id": req.params["command"], "status": "running", "mode": "pipes"}),
            )
        }

        let (_root_dir, root) =
            super::super::test_support::test_root("bash-remote-runtime-metadata");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| config.bash.worker_wait_max_ms = 60_000);
        let (_task_dir, task) =
            accepted_task_past_runner_timeout_for_test(ctx.bash_background(), "deadline-session");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let timing = BashTimingForTest::new(Instant::now());
        // The wait window has elapsed. Keep the fallback reply timer paused
        // so the call must move the command to the background to answer.
        let receipt = Instant::now() - Duration::from_secs(60);
        let mut reply = with_bash_timing_for_test(Some(timing), || {
            deadline_test_call_owned(
                &executor,
                &root,
                dispatch_registered_task,
                json!({"command": task.task_id(), "wait": true}),
                receipt,
                true,
            )
        });
        let completion = tokio::time::timeout(Duration::from_secs(5), reply.recv())
            .await
            .expect("remote timeout metadata must not suppress promotion at the wait cap")
            .unwrap();
        let response = completion.response_for_test();
        assert_eq!(response.data["task_id"], task.task_id());
        assert_eq!(response.data["status"], "running");
        let state = task.test_lock_state().unwrap();
        assert!(!state.metadata().is_terminal());
        assert!(!state.metadata().remote.as_ref().unwrap().cancel_requested);
    }

    /// The fake runner's connection file for [`remote_runon_stub`]; a dispatch
    /// function is a plain `fn`, so it cannot capture one.
    static REMOTE_RUNON_CONNECTION: std::sync::LazyLock<
        std::sync::Mutex<std::collections::HashMap<PathBuf, PathBuf>>,
    > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

    /// Runs the bash handler with a remote policy pointing at the fake runner.
    pub(in crate::subc) fn remote_runon_stub(mut req: RawRequest, ctx: &AppContext) -> Response {
        req.params
            .as_object_mut()
            .unwrap()
            .entry("workdir")
            .or_insert_with(|| json!(ctx.config().project_root));
        let launch = crate::bash_background::RemoteLaunch {
            explicit_runon: false,
            requested_platform: None,
            requested_vcpus: None,
            requested_memory_mib: None,
            requested_network: None,
            configured_env_names: Vec::new(),
            return_paths: Vec::new(),
            approved_workdir_folders: Vec::new(),
            refresh_workdir_folders: None,
            connection_file: REMOTE_RUNON_CONNECTION
                .lock()
                .unwrap()
                .get(ctx.config().project_root.as_ref().unwrap())
                .cloned(),
            harness: "broca".into(),
            session: "session".into(),
            params: crate::exec_remote::FrozenParams {
                remote_exec: Some(crate::exec_remote::policy::RemoteExecPolicy {
                    enabled: true,
                    ..Default::default()
                }),
                ..Default::default()
            },
        };
        crate::bash_background::with_remote_policy(Some(launch), || {
            crate::commands::bash::handle(&req, ctx)
        })
    }

    #[tokio::test]
    async fn subc_blocking_runon_queued_past_its_timeout_answers_with_job_and_phase() {
        use aft_engine::test_bridge::bash_remote::remote_wire::{daemon, id, Script};
        // Keep the accepted job queued until the call hands it back.
        let daemon = daemon(Script::GatedStages { position: 7 }, "exec-remote/v1").await;
        let (dir, root) = super::super::test_support::test_root("remote-handback");
        REMOTE_RUNON_CONNECTION
            .lock()
            .unwrap()
            .insert(dir.path().into(), daemon.connection().clone());
        assert!(crate::git_test_support::git_command()
            .args(["init", "--quiet"])
            .current_dir(dir.path())
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_COMMON_DIR")
            .status()
            .unwrap()
            .success());
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(dir.path().into());
            config.remote_exec.enabled = true;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let timeout_ms = 10_000;
        let mut rx = deadline_test_call(
            &executor,
            &root,
            remote_runon_stub,
            json!({"command":"uname -s", "runon":"linux", "wait":true, "timeout":timeout_ms, "foreground_orchestrate":true}),
        );
        // The OpenCode and Pi plugins stop waiting for this call 10 s after
        // its `timeout`.
        let transport_deadline = Duration::from_millis(timeout_ms + 10_000);
        let done = tokio::time::timeout(transport_deadline, rx.recv())
            .await
            .expect("a blocking runon call must answer before the transport deadline")
            .unwrap();
        let response = done.response_for_test();
        assert!(response.success, "{response:?}");
        // The call's timeout counts time spent while the system is suspended,
        // so a test stopwatch can read slightly under it. Check the reply's
        // handback reason instead of timing the call.
        let output = response.data["output"].as_str().unwrap();
        assert!(
            output.contains(
                "The remote command did not finish within 10s, the longest this call waits"
            ),
            "{output}"
        );
        assert_eq!(response.data["status"], "running", "{response:?}");
        assert_eq!(response.data["remote_phase"], "queued", "{response:?}");
        assert_eq!(response.data["queue_position"], 7, "{response:?}");
        assert_eq!(response.data["remote_job_id"], id().to_string());
        let cancels = || {
            daemon
                .log()
                .lock()
                .unwrap()
                .iter()
                .filter(|(header, body)| {
                    body["method"] == "exec.cancel" || header.ty == subc_protocol::FrameType::Cancel
                })
                .count()
        };
        assert_eq!(cancels(), 0, "the queued job must not be cancelled");
        // The queued runon job still leaves the queue and completes in the
        // background after the call returned.
        let task_id = response.data["task_id"].as_str().unwrap().to_string();
        daemon.output_gate().notify_one();
        daemon.completion_gate().notify_one();
        let finished = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let snapshot = ctx
                    .bash_background()
                    .observed_status(&task_id, "deadline-session", 0)
                    .unwrap();
                if snapshot.info.status.is_terminal() {
                    return snapshot;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            finished.info.status,
            crate::protocol::BgTaskStatus::Completed
        );
        assert_eq!(cancels(), 0);
    }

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
            // Request-level Cancel only closes an observation at ck-motor;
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

        #[cfg(unix)]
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

    pub(in crate::subc) async fn capture_fixture(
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
        assert!(crate::git_test_support::git_command()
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
            let (reply, promoted) = foreground_runon_reply(
                response,
                Some(Instant::now()),
                background,
                &capture_cancel(),
                None,
                1_000,
                false,
                true,
                BashHintNames::CATALOG,
            );
            assert_eq!(promoted, !background);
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
            // The line of an accepted job replaces the one it had before.
            let preparing = "The remote job is preparing its build host (3m so far).";
            let accepted = crate::commands::bash_orchestrate::with_waiting_line(
                accepted,
                Some(preparing.into()),
            );
            let output = accepted.data["output"].as_str().unwrap();
            assert_eq!(output.lines().last(), Some(preparing));
            assert!(!output.contains(note), "{output}");
        }
    }

    #[derive(Clone, Copy)]
    enum ReplyDecided {
        AfterAcceptance,
        BeforeAcceptance,
    }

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
                    !response
                        .data
                        .to_string()
                        .contains(REMOTE_INPUT_CAPTURE_WARNING),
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
        tokio::time::timeout(Duration::from_secs(15), async {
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
            tokio::time::timeout(Duration::from_secs(30), received.recv())
                .await
                .expect("remote pending-state observation keeps the local call alive")
                .unwrap();
        }
        assert!(done.try_recv().is_err());
        daemon.acceptance_gate().notify_one();
        let completed = tokio::time::timeout(Duration::from_secs(30), done.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(completed.response_for_test().data["exit_code"], 0);
    }

    #[tokio::test]
    async fn runon_capture_client_cancel_releases_task_handle() {
        capture_interrupt_call(false).await;
    }

    #[tokio::test]
    async fn runon_capture_module_drain_releases_task_handle() {
        capture_interrupt_call(true).await;
    }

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
            tokio::time::timeout(
                Duration::from_secs(30),
                timing.capture_registered.notified(),
            )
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
            let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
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

    #[tokio::test]
    async fn prepared_wait_limit_reply_follows_a_job_that_starts_before_the_deadline() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        const SESSION: &str = "deadline-session";
        let (daemon, _dir, root, executor, ctx) =
            capture_fixture(Script::GatedStages { position: 1 }).await;
        let mut rx = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "background":true, "timeout":10000}),
        );
        let launch = tokio::time::timeout(Duration::from_secs(60), rx.recv())
            .await
            .unwrap()
            .unwrap()
            .result
            .unwrap();
        let task_id = launch.response.data["task_id"].as_str().unwrap().to_owned();
        wait_for_task_state(&ctx, "Accepted", |registry| {
            registry.runon_inputs_captured(&task_id, SESSION) == Some(true)
        })
        .await;
        let registry = ctx.bash_background();
        let prepare = || {
            BlockingCapHandoff::prepare(
                registry,
                &task_id,
                SESSION,
                "cap",
                600_000,
                WaitLimitCaller::RunnerWorker,
                true,
                BashHintNames::CATALOG,
            )
        };
        let text = |handoff: BlockingCapHandoff| {
            let response = handoff.choose(registry, &task_id, SESSION);
            response.data["output"].as_str().unwrap().to_owned()
        };
        let prepared_while_queued = prepare();
        let queued = text(prepare());
        assert!(
            queued.starts_with(&format!("The command hasn't started yet, after 10 minutes; it keeps waiting in the background as {task_id} and was not killed.")),
            "{queued}"
        );
        assert!(!queued.contains("It has run for"), "{queued}");

        daemon.output_gate().notify_one();
        wait_for_task_state(&ctx, "running", |registry| {
            registry
                .remote_progress(&task_id, SESSION)
                .is_some_and(|progress| {
                    progress.phase == crate::bash_background::registry::remote::RemotePhase::Running
                })
        })
        .await;
        let running = text(prepared_while_queued);
        assert!(
            running.starts_with(&format!("The command is still running after 10 minutes, so it now runs in the background as {task_id}; it was not killed.")),
            "{running}"
        );
        assert!(running.contains("It has run for 600s."), "{running}");
        wait_for_task_state(&ctx, "completed", |registry| {
            daemon.completion_gate().notify_one();
            registry.is_task_terminal(&task_id)
        })
        .await;
    }

    /// The module loop answers a held foreground call itself when a drain is
    /// due (see `answer_held_bash_calls_from_module_loop`). Once the runner's
    /// Accepted is recorded, that answer is the drain-detach reply for a live
    /// task: status `running`, without the input-capture warning. The answer
    /// before Accepted is covered by
    /// `runon_capture_restart_module_loop_reports_pending_until_accepted`.
    /// The remote handler is held until Accepted is recorded, so the call
    /// reaches the module loop's held-call table only afterwards.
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
        assert!(
            !body.to_string().contains(REMOTE_INPUT_CAPTURE_WARNING),
            "{body}"
        );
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
        tokio::time::timeout(
            Duration::from_secs(30),
            timing.capture_registered.notified(),
        )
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

    /// An edit made while the job ran stays. The returned file goes beside it,
    /// and the completion names it.
    #[tokio::test]
    async fn background_runon_return_keeps_a_local_edit_and_goes_beside_it() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, dir, root, executor, ctx) = capture_fixture_with_claims(
            Script::GatedReturnVector("failed-missing"),
            &["exec-remote/v1", "exec-remote-return/v2"],
        )
        .await;
        let hello = dir.path().join("dist/hello.txt");
        std::fs::create_dir_all(hello.parent().unwrap()).unwrap();
        std::fs::write(&hello, "as submitted").unwrap();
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
        let task_id = done.response_for_test().data["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        std::fs::write(&hello, "edited while the job ran").unwrap();
        daemon.acceptance_gate().notify_one();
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
        assert!(
            completion.output_preview.contains(
                "dist/hello.txt: returned (5 bytes) as dist/hello.txt.returned-00000001; the local file changed after the job's copy was taken, so it was kept\n"
            ),
            "{}",
            completion.output_preview
        );
        assert_eq!(
            std::fs::read_to_string(&hello).unwrap(),
            "edited while the job ran"
        );
        assert_eq!(
            std::fs::read(dir.path().join("dist/hello.txt.returned-00000001")).unwrap(),
            b"hello"
        );
    }

    /// A runner refusal after the early launch reply still reaches the caller
    /// through the completion for the task id that reply named.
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

    async fn assert_background_runon_launch_failure(case: &str, worker: bool, written: bool) {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let script = if case == "capacity" {
            Script::GatedPreStartRefusal {
                reason: "runner_full",
                detail: Some("hosted_host_full"),
            }
        } else {
            Script::Plain
        };
        let claims: &[&str] = if case == "capability" {
            &["unrelated/v1"]
        } else {
            &["exec-remote/v1"]
        };
        let (daemon, dir, root, executor, ctx) = capture_fixture_with_claims(script, claims).await;
        let outside = (case == "checkout boundary").then(|| tempfile::tempdir().unwrap());
        let command = match case {
            "tracked edit" => {
                std::fs::write(dir.path().join("source.rs"), "original\n").unwrap();
                assert!(crate::git_test_support::git_command()
                    .args(["add", "source.rs"])
                    .current_dir(dir.path())
                    .status()
                    .unwrap()
                    .success());
                "printf replacement > source.rs".to_owned()
            }
            "checkout boundary" => {
                let path = outside.as_ref().unwrap().path();
                assert!(crate::git_test_support::git_command()
                    .args(["init", "--quiet"])
                    .current_dir(path)
                    .status()
                    .unwrap()
                    .success());
                format!("cd '{}' && printf must-not-run", path.display())
            }
            _ => "printf must-not-run".to_owned(),
        };
        let timing = BashTimingForTest::new(Instant::now());
        let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
            deadline_test_call_controlled(
                &executor,
                &root,
                held_remote_runon_stub,
                json!({"command":command, "runon":"linux", "background":true}),
                Instant::now(),
                worker,
                worker,
                Arc::new(DispatchPathMetrics::new()),
                capture_cancel(),
            )
        });
        tokio::time::timeout(Duration::from_secs(30), timing.committed.notified())
            .await
            .unwrap();
        let task = timing.task_id.lock().unwrap().clone().unwrap();
        if case == "capacity" {
            daemon.wait_for_requests("exec.run", 1).await;
            daemon.acceptance_gate().notify_one();
        }
        let session = "deadline-session";
        wait_for_task_state(&ctx, "refusal recorded", |registry| {
            registry
                .runon_launch_state(&task, session)
                .is_some_and(|s| s.terminal.is_some())
                && registry.runon_launch_pending(&task, session) == Some(false)
        })
        .await;
        BashTimingForTest::release(&timing.result);
        let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        let code = match case {
            "tracked edit" => "runon_edits_checkout",
            "checkout boundary" => "runon_cd_outside_checkout",
            _ => "remote_unavailable",
        };
        assert_eq!(response.data["code"], code, "{response:?}");
        assert_eq!(response.data["task_id"], task);
        let registry = ctx.bash_background();
        assert!(
            !registry.has_completions_for_session(Some(session)),
            "the unwritten reply still owns the refusal"
        );
        assert!(
            !registry
                .notice_metadata(&task)
                .unwrap()
                .completion_delivered
        );
        if written {
            let mut policy = super::super::wire::ToolResponsePolicy::from(BindTrust::FirstParty);
            policy.model_only = worker;
            policy.tool_result_body = worker;
            let mut frame = done.reply_frame_for_test(policy);
            frame.prepare_client_delivery().unwrap();
            drop(done);
            // Shown when the wait fails: an acknowledgement needs the refusal
            // at the start of the reply that was written.
            let written = format!(
                "written refusal acknowledged, reply {}",
                String::from_utf8_lossy(frame.body())
            );
            frame.finish_ack_write(true);
            wait_for_task_state(&ctx, &written, |registry| {
                registry
                    .notice_metadata(&task)
                    .unwrap()
                    .completion_delivered
            })
            .await;
            // The call hands its task to the background on another thread,
            // which can run after the reply was written.
            assert!(registry.promote(&task, session).unwrap());
            assert!(
                registry
                    .notice_metadata(&task)
                    .unwrap()
                    .completion_delivered,
                "a late handover must not reopen the written refusal"
            );
            assert!(!registry.has_completions_for_session(Some(session)));
            let status = admission_status(&ctx, &task);
            assert_eq!(status.data["code"], code, "{status:?}");
        } else {
            let (writer, mut frames) = mpsc::channel(1);
            handle_bash_deferred_completion(
                &writer,
                done,
                (&HashMap::new(), None),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &Arc::new(Notify::new()),
                &DispatchPathMetrics::new(),
            )
            .await
            .unwrap();
            assert!(
                frames.try_recv().is_err(),
                "the closed route cannot accept the reply"
            );
            wait_for_task_state(&ctx, "undelivered refusal queued", |registry| {
                registry.has_completions_for_session(Some(session))
            })
            .await;
            let pending = registry.drain_completions_for_session(Some(session));
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].task_id, task);
            assert!(
                !registry
                    .notice_metadata(&task)
                    .unwrap()
                    .completion_delivered
            );
        }
    }

    #[tokio::test]
    async fn background_runon_checkout_edit_refusal_is_delivered_once() {
        assert_background_runon_launch_failure("tracked edit", false, true).await;
    }

    #[tokio::test]
    async fn background_runon_checkout_boundary_refusal_is_delivered_once() {
        assert_background_runon_launch_failure("checkout boundary", false, true).await;
    }

    #[tokio::test]
    async fn background_runon_capacity_refusal_is_delivered_once_for_worker() {
        assert_background_runon_launch_failure("capacity", true, true).await;
    }

    #[tokio::test]
    async fn background_runon_missing_capability_refusal_is_delivered_once() {
        assert_background_runon_launch_failure("capability", false, true).await;
    }

    #[tokio::test]
    async fn background_runon_lost_refusal_reply_leaves_completion_pending() {
        assert_background_runon_launch_failure("tracked edit", false, false).await;
    }

    #[cfg(unix)]
    fn failing_local_start_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
        crate::bash_background::start_error::fault::with_errno_at_start(
            move || {
                timing.committed.notify_one();
                BashTimingForTest::wait(&timing.result, "failed start release");
                libc::EAGAIN
            },
            || crate::commands::bash::handle(&req, ctx),
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_local_spawn_failure_reaches_the_service_client_once() {
        for (background, handed_off, message) in [
            (false, false, false),
            (true, false, false),
            (false, true, false),
            (true, true, false),
            (false, false, true),
        ] {
            for scrub in [false, true] {
                assert_local_start_failure_delivery(background, handed_off, message, scrub).await;
            }
        }
    }

    #[cfg(unix)]
    async fn assert_local_start_failure_delivery(
        background: bool,
        handed_off: bool,
        message: bool,
        scrub: bool,
    ) {
        use crate::bash_background::persistence::read_task;
        use aft_engine::test_bridge::bash_remote::BgTaskTestExt as _;
        const SESSION: &str = "deadline-session";

        let (dir, root) = super::super::test_support::test_root("local-spawn-refusal");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(dir.path().join("storage"));
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
            config.experimental_bash_background = true;
        });
        let (push_tx, mut pushes) = mpsc::unbounded_channel();
        ctx.set_progress_sender(Some(Arc::new(Box::new(move |frame| {
            if let crate::protocol::PushFrame::BashCompleted(completion) = frame {
                let _ = push_tx.send(completion);
            }
        }))));
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let timing = BashTimingForTest::new(Instant::now());
        BashTimingForTest::release(&timing.admission);
        let mut replies = with_bash_timing_for_test(Some(timing.clone()), || {
            deadline_test_call(
                &executor,
                &root,
                failing_local_start_stub,
                json!({"command":"printf must-not-run", "background":background, "wait":message}),
            )
        });
        tokio::select! {
            _ = BashTimingForTest::event(&timing.committed, "process creation attempted") => {},
            early = replies.recv() => panic!("launch did not reach the injected error: {:?}", early.map(|reply| copy_response(reply.response_for_test()))),
        }
        if scrub {
            // Register before the failure is recorded. Registering earlier
            // would require starting the output-reader binary, which this
            // service unit test (unlike the shell fixture) does not provide.
            let registry = ctx.bash_background();
            registry.set_local_secret_scrubbing(true);
            let scope = serde_json::from_value(json!({
                "owner":{"kind":"reserved","module_id":"prefrontal-core"},
                "ref":"start-test", "scope_epoch":1, "kind":"head", "owner_authorized":true
            }))
            .unwrap();
            registry
                .register_local_secret_mask(
                    SESSION,
                    &scope,
                    "0123456789abcdef0123456789abcdef",
                    b"chat-value-2571",
                )
                .unwrap();
        }
        if message {
            // While starting, there is no foreground wait to detach. A pending
            // message cannot turn a subsequent inline failure into a handoff.
            assert!(!ctx.bash_background().request_wait_mode_detach(SESSION));
        }
        if handed_off {
            timing.startup.fire.notify_one();
        } else {
            BashTimingForTest::release(&timing.result);
        }
        let done = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        let io_reason = std::io::Error::from_raw_os_error(libc::EAGAIN).to_string();
        if handed_off {
            assert!(response.success, "{response:?}");
            assert!(response.data["task_id"].is_string());
            assert!(!done.text_for_test().unwrap().contains(&io_reason));
        } else {
            assert_eq!(response.data["code"], "execution_failed", "{response:?}");
            assert_eq!(done.text_for_test().unwrap().matches(&io_reason).count(), 1);
        }
        assert!(
            response.data.get("bg_completions").is_none(),
            "{response:?}"
        );
        let mut frame = done.reply_frame_for_test(BindTrust::FirstParty.into());
        drop(done);
        frame.prepare_client_delivery().unwrap();
        frame.finish_ack_write(true);
        if handed_off {
            BashTimingForTest::release(&timing.result);
            let notice = tokio::time::timeout(Duration::from_secs(30), pushes.recv())
                .await
                .unwrap()
                .unwrap();
            let text =
                super::super::bash_notice_text::completion(&serde_json::to_value(notice).unwrap());
            assert!(text.contains("Command did not run:"), "{text}");
            assert_eq!(text.matches(&io_reason).count(), 1, "{text}");
            assert!(!text.contains("withheld"), "{text}");
        }
        let tasks = ctx.bash_background().list(0);
        assert_eq!(tasks.len(), 1);
        let task = &tasks[0].info.task_id;
        if !handed_off {
            wait_for_task_state(&ctx, "local failure acknowledged", |registry| {
                registry
                    .notice_metadata(task)
                    .is_some_and(|meta| meta.completion_delivered)
            })
            .await;
            assert!(!ctx
                .bash_background()
                .has_completions_for_session(Some(SESSION)));
        }
        let task = ctx.bash_background().test_task(task).unwrap();
        let record = read_task(&task.paths().json).unwrap();
        assert_eq!(record.completion_delivered, !handed_off);
        assert!(record
            .no_start_completion_text()
            .unwrap()
            .contains(&io_reason));
        assert!(pushes.try_recv().is_err(), "duplicate completion push");
    }

    /// The runner refuses a background job while the launch reply is on its way
    /// out, so the refusal replaces that reply. The caller has it then, and
    /// must not get it again as a completion.
    #[tokio::test]
    async fn background_runon_refusal_swapped_into_the_reply_is_not_queued_again() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, dir, root, executor, ctx) = capture_fixture(Script::GatedPreStartRefusal {
            reason: "unreachable",
            detail: None,
        })
        .await;
        let args = json!({"command":"uname -s", "runon":"linux", "background":true});
        let mut rx = capture_call(&executor, &root, args.clone());
        daemon.wait_for_requests("exec.run", 1).await;
        let launched = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .expect("background launch must answer before the runner refuses")
            .unwrap();
        let live = copy_response(launched.response_for_test());
        let task_id = live.data["task_id"].as_str().unwrap().to_owned();
        assert_eq!(live.data["status"], "starting", "{live:?}");
        daemon.acceptance_gate().notify_one();
        wait_for_task_state(&ctx, "refusal completion queued", |registry| {
            registry.has_completions_for_session(Some("deadline-session"))
        })
        .await;

        let swapped = recheck_runon_capture(
            ToolCallResult {
                text: launched.text_for_test().unwrap().to_owned(),
                response: live,
            },
            &ctx,
            &task_id,
            "deadline-session",
            &crate::subc_format::FormatContext::from_tool_call("bash", &args, dir.path()),
        )
        .await;
        assert_eq!(
            swapped.response.data["code"], "remote_unavailable",
            "{:?}",
            swapped.response
        );
        assert!(
            !ctx.bash_background()
                .has_completions_for_session(Some("deadline-session")),
            "the refusal was delivered in the reply"
        );
    }

    /// A kill recorded while the background task's worker is still opening
    /// its runner route (before `exec.run` is sent) ends the task there: the
    /// worker checks for the cancellation before dispatch and never submits
    /// the command.
    #[tokio::test]
    async fn background_runon_kill_before_submission_never_dispatches() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        let (daemon, _dir, root, executor, ctx) = capture_fixture(Script::GatedRoute).await;
        let mut replies = capture_call(
            &executor,
            &root,
            json!({"command":"uname -s", "runon":"linux", "background":true}),
        );
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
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
        let killed = tokio::time::timeout(Duration::from_secs(30), kill)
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
        tokio::time::timeout(Duration::from_secs(15), async {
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
        // The stop request was accepted, so the reply is no error, and its
        // text stays the one that says what may still happen.
        assert!(killed.success, "{killed:?}");
        let pending = killed.data["cancel_pending"].as_str().unwrap();
        assert_eq!(
            crate::subc_format::format_response("bash_kill", &killed, false),
            pending
        );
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
        tokio::time::timeout(Duration::from_secs(15), async {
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
        let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
            .await
            .unwrap()
            .unwrap();
        let task_id = reply.response_for_test().data["task_id"]
            .as_str()
            .unwrap()
            .to_owned();
        tokio::time::timeout(Duration::from_secs(15), async {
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
        tokio::time::timeout(Duration::from_secs(15), async {
            while !ctx.bash_background().is_task_terminal(&task_id) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("runner terminal");
        assert_eq!(stop().await.items[0].outcome, outcomes::ALREADY_FINISHED);
    }

    /// A codemode agent run's shell call as AFT admits it: the run route,
    /// bound under the run's `ephemeral` scope, acts for the head route bound
    /// under the run's parent scope, in the head's session `deadline-session`.
    /// Returns the admitted identity, the call's wait state as the frame loop
    /// builds it from that identity, and the run's and the head's scopes.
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
    fn owner_status(ctx: &AppContext, task_id: &str) -> crate::bash_background::BgTaskInfo {
        ctx.bash_background()
            .observed_status(task_id, "deadline-session", 0)
            .expect("the head's session reads the program's task")
            .info
    }

    /// The completion the head's session receives for `task_id`.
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

    /// While a job waits, the launch reply, the restart handoff and bash_status
    /// say whether its files may change. A job with an ID already counts as
    /// running then, so the status text can't rely on the "starting" status.
    #[tokio::test]
    async fn waiting_runon_replies_say_whether_the_files_are_copied() {
        use aft_engine::test_bridge::bash_remote::remote_wire::Script;
        for (script, copied) in [
            (Script::PlacementWait { job_id: true }, false),
            (Script::CopiedThenGatedAcceptance, true),
        ] {
            let (daemon, _dir, root, executor, ctx) =
                capture_fixture_with_claims(script, &["exec-remote/v1", "exec-remote-progress/v1"])
                    .await;
            ctx.update_config(|config| config.foreground_wait_window_ms = 3_000);
            let mut rx = capture_call(
                &executor,
                &root,
                json!({"command":"uname -s", "runon":"linux", "timeout":600_000}),
            );
            let done = tokio::time::timeout(Duration::from_secs(30), rx.recv())
                .await
                .unwrap()
                .unwrap();
            let task_id = done.response_for_test().data["task_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let request = crate::protocol::RawRequest {
                id: "waiting-status".into(),
                command: "bash_status".into(),
                params: json!({"task_id": task_id}),
                session_id: Some("deadline-session".into()),
                lsp_hints: None,
            };
            let status = crate::commands::bash_status::handle(&request, &ctx);
            assert_eq!(status.data["status"], "running", "{status:?}");
            let status = crate::subc_format::format_response("bash_status", &status, false);
            let cached = ctx
                .bash_background()
                .drain_reply_cache(&task_id, "deadline-session")
                .snapshot();
            assert_eq!(cached.inputs_captured, Some(false));
            assert_eq!(cached.inputs_copied, copied);
            for text in [done.text_for_test().unwrap(), status.as_str()] {
                assert_eq!(text.contains(REMOTE_INPUTS_COPIED_NOTE), copied, "{text}");
                assert_ne!(
                    text.contains(REMOTE_INPUT_CAPTURE_WARNING),
                    copied,
                    "{text}"
                );
            }
            daemon.acceptance_gate().notify_one();
        }
    }

    /// A remote job the runner accepts and finishes inside the foreground
    /// window answers inline with its result, exactly like a fast local
    /// command: no promotion, no capture warning, no background completion.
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
                text.contains("remote outcome unknown; the job may have had outside effects through outbound network access, so check before rerunning"),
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

    /// A deadline or drain can use the launch projection before terminal output
    /// rendering finishes. Hold that rendering so the reply must get the saved
    /// unknown-outcome advice from the same publication as the terminal status.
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
                result.text.contains("remote outcome unknown; the job may have had outside effects through outbound network access, so check before rerunning"),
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
        let launched = tokio::time::timeout(Duration::from_secs(30), rx.recv())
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
            swapped.text.contains("check before rerunning"),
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
    #[test]
    fn runon_capture_accepted_reply_does_not_queue_for_blocking_pool() {
        assert_capture_reply_without_blocking_pool(false);
    }

    #[test]
    fn runon_capture_refused_reply_does_not_queue_for_blocking_pool() {
        assert_capture_reply_without_blocking_pool(true);
    }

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
                    tokio::time::timeout(Duration::from_secs(30), timing.startup.armed.notified())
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
            "The build server may still need your files. Don't edit them or remove the folder while bash_status shows this line."), "{response:?}");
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
        assert!(!done
            .text_for_test()
            .unwrap()
            .contains(REMOTE_INPUT_CAPTURE_WARNING));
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

    fn hold_admission_lock(
        executor: &Arc<Executor>,
        watchdog: Duration,
    ) -> (std::sync::mpsc::Sender<()>, std::thread::JoinHandle<()>) {
        let holder_executor = executor.clone();
        let (held_tx, held_rx) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let holder = std::thread::spawn(move || {
            holder_executor.hold_state_lock_for_test(|| {
                held_tx.send(()).unwrap();
                released
                    .recv_timeout(watchdog)
                    .expect("release admission lock");
            })
        });
        held_rx.recv_timeout(watchdog).expect("hold admission lock");
        (release, holder)
    }

    #[tokio::test]
    async fn bash_deadline_refuses_contended_admission_lock() {
        let (_dir, root) = super::super::test_support::test_root("bash-admission-lock");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), super::super::test_support::test_ctx());
        let watchdog = Duration::from_secs(30);
        let (release, holder) = hold_admission_lock(&executor, watchdog);
        let received_at = Instant::now();
        let budget = crate::blocking_wait::ReplyBudget::new(
            received_at,
            Some(received_at + Duration::from_secs(1)),
        );
        let mut rx = deadline_test_call_owned(
            &executor,
            &root,
            running_bash_stub,
            json!({"command":"sleep 3"}),
            budget,
            false,
        );
        let done = tokio::time::timeout(watchdog, rx.recv())
            .await
            .expect("admission must reply while the scheduler state is held")
            .unwrap();
        release.send(()).expect("the lock holder must not time out");
        holder.join().unwrap();
        assert_eq!(done.response_for_test().data["code"], "executor_busy");
    }

    #[tokio::test]
    async fn bash_admits_when_scheduler_lock_contention_clears() {
        use std::sync::atomic::{AtomicU64, Ordering};

        static ELAPSED_MS: AtomicU64 = AtomicU64::new(0);

        let (_dir, root) = super::super::test_support::test_root("bash-admission-retry");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), super::super::test_support::test_ctx());
        let watchdog = Duration::from_secs(30);
        let (release, holder) = hold_admission_lock(&executor, watchdog);
        let received_at = Instant::now();
        let budget = crate::blocking_wait::ReplyBudget::new(
            received_at,
            Some(received_at + Duration::from_secs(10)),
        )
        .with_manual_clock(&ELAPSED_MS);
        admission::SCHEDULER_RETRY_HOOKS.with(|slot| {
            assert!(slot
                .replace(Some(admission::SchedulerRetryHooks {
                    before_lookup: Box::new(move || {
                        // Model a preempted lock holder: 250 ms elapses while it
                        // holds the lock, but the client still has time for a reply.
                        ELAPSED_MS.store(250, Ordering::SeqCst);
                        release.send(()).expect("the lock holder must not time out");
                        holder.join().unwrap();
                    }),
                    after_lookup: None,
                }))
                .is_none());
        });
        let mut rx = deadline_test_call_owned(
            &executor,
            &root,
            |req, _| Response::success(req.id, json!({"output":"admitted"})),
            json!({"command":"printf admitted"}),
            budget,
            false,
        );
        let done = tokio::time::timeout(watchdog, rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        assert_eq!(budget.elapsed(), Duration::from_millis(250));
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["output"], "admitted");
    }

    #[tokio::test]
    async fn bash_cancels_admission_while_scheduler_lock_is_held() {
        static ELAPSED_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

        let (_dir, root) = super::super::test_support::test_root("bash-admission-cancel");
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), super::super::test_support::test_ctx());
        let watchdog = Duration::from_secs(30);
        let (release, holder) = hold_admission_lock(&executor, watchdog);
        let (lookup_started, started) = oneshot::channel();
        let (lookup_finished, finished) = oneshot::channel();
        admission::SCHEDULER_RETRY_HOOKS.with(|slot| {
            assert!(slot
                .replace(Some(admission::SchedulerRetryHooks {
                    before_lookup: Box::new(move || lookup_started.send(()).unwrap()),
                    after_lookup: Some(Box::new(move |found| lookup_finished.send(found).unwrap())),
                }))
                .is_none());
        });

        let received_at = Instant::now();
        let budget = crate::blocking_wait::ReplyBudget::new(received_at, None)
            .with_manual_clock(&ELAPSED_MS);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let mut replies = deadline_test_call_controlled(
            &executor,
            &root,
            |_, _| panic!("a cancelled admission must not dispatch"),
            json!({"command":"printf not-admitted"}),
            budget,
            false,
            false,
            metrics.clone(),
            deadline_test_cancel(),
        );
        tokio::time::timeout(watchdog, started)
            .await
            .unwrap()
            .unwrap();
        let route = RouteChannel {
            channel: 1,
            epoch: 1,
        };
        assert!(metrics.held_bash_calls.request_cancel(route, 1));

        // The reply must settle the call without advancing the reply clock or
        // letting the lookup acquire the lock. The watchdog only breaks a hang.
        let done = tokio::time::timeout(watchdog, replies.recv())
            .await
            .expect("cancellation must not wait for the scheduler lock")
            .unwrap();
        assert!(done.settles_hold);
        assert_eq!(done.response_for_test().data["code"], "request_cancelled");

        release.send(()).expect("the lock holder must not time out");
        holder.join().unwrap();
        assert!(
            tokio::time::timeout(watchdog, finished)
                .await
                .unwrap()
                .unwrap(),
            "the late lookup must still find the registered actor"
        );
        assert!(
            tokio::time::timeout(watchdog, replies.recv())
                .await
                .unwrap()
                .is_none(),
            "the late lookup must not emit a second terminal completion"
        );
    }

    async fn deadline_queue_case(saturation: bool) {
        let watchdog = Duration::from_secs(30);
        let (_dir, root) = super::super::test_support::test_root("bash-deadline");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| config.project_root = Some(root.as_path().into()));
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
                    let _ = release_rx.recv_timeout(watchdog);
                    Response::success("long-writer", json!({}))
                }),
            );
            started_rx.recv_timeout(watchdog).unwrap();
            holders.push((release_tx, holder));
        }
        let timing = BashTimingForTest::new(Instant::now());
        let mut rx = with_bash_timing_for_test(Some(timing.clone()), || {
            deadline_test_call(
                &executor,
                &root,
                |req, ctx| {
                    let path = ctx
                        .config()
                        .project_root
                        .as_ref()
                        .unwrap()
                        .join("late-command");
                    std::fs::write(path, b"dispatched").unwrap();
                    Response::success(req.id, json!({}))
                },
                json!({"command":"printf ran"}),
            )
        });
        // Expire startup only after the scheduler has queued Bash behind the
        // holders, rather than racing the thread that submits the job.
        tokio::time::timeout(watchdog, async {
            while executor.queued_lane_for_test(&root, "deadline-call") != Some(Lane::Mutating) {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("bash must queue behind the holders");
        timing.startup.fire.notify_one();
        let done = tokio::time::timeout(watchdog, rx.recv()).await;
        for (release_tx, holder) in holders {
            release_tx.send(()).unwrap();
            holder.await.unwrap();
        }
        let done = done
            .expect("bash must refuse before the transport deadline")
            .unwrap();
        let response = done.response_for_test();
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "bash_start_deadline");
        let message = response.data["message"].as_str().unwrap();
        assert!(
            message.ends_with("slow startup step: executor admission; command was not started"),
            "{message}"
        );
        // Naming the root writer is best effort: the refusal must not wait
        // for the scheduler lock just to include the writer's identity.
        assert!(
            if saturation {
                message.contains("executor workers saturated")
            } else {
                message.contains("queued behind root Mutating job long-writer")
                    || message.contains("queued for executor admission or scheduler lock")
            },
            "{message}"
        );
        assert!(tokio::time::timeout(watchdog, rx.recv())
            .await
            .expect("the refused startup job must settle once the holders leave")
            .is_none());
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
                        WaitLimitCaller::Primary,
                        false,
                        BashHintNames::CATALOG,
                        &executor,
                        &root,
                        token,
                        false,
                        crate::bash_background::BashStartupStep::Admission,
                        false,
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

    #[cfg(unix)]
    #[test]
    fn bash_deadline_warning_names_running_profile_work_and_spawned_git_helpers() {
        fn hold_during_git_policy(req: RawRequest, ctx: &AppContext) -> Response {
            use aft_engine::test_bridge::bash_remote::{
                git_policy_cache_support::{git_ok, with_next_git_spawn_checkpoint, Fixture},
                sandbox_spawn::install_sandbox_launcher_for_test,
            };

            let fixture = Fixture::new();
            let config = ctx.config();
            let root = config.project_root.as_deref().unwrap();
            fixture.register_root(root);
            git_ok(root, &["init", "--quiet"]);
            let _launcher =
                install_sandbox_launcher_for_test(root, std::env::current_exe().unwrap());
            let profile_ctx = super::super::test_support::test_ctx();
            profile_ctx.update_config(|profile_config| {
                profile_config.project_root.clone_from(&config.project_root);
                profile_config.storage_dir.clone_from(&config.storage_dir);
                profile_config.sandbox.profile.head = crate::config::SandboxMode::Standard;
                profile_config.github.shim = false;
                profile_config.git.co_author = "off".into();
            });
            with_next_git_spawn_checkpoint(hold_startup_checkpoint, || {
                running_bash_stub(req, &profile_ctx)
            })
        }

        let (response, lines) = crate::logging::capture_log_lines(|| {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(async {
                    let (mut startup, done) = startup_case(hold_during_git_policy, 3_000).await;
                    let response = done.response_for_test().data.clone();
                    startup.finish().await;
                    assert!(!startup.call.dir.path().join("started-command").exists());
                    response
                })
        });

        assert_eq!(response["code"], "bash_start_deadline");
        let message = response["message"].as_str().unwrap();
        assert!(message.contains("Git policy discovery"), "{message}");
        assert!(!message.contains("git_helpers"), "{message}");
        let warning = lines
            .iter()
            .find(|line| line.starts_with("WARN ") && line.contains("bash startup reply deadline"))
            .expect("startup deadline warning was captured");
        let steps = warning.split_once("steps=").unwrap().1;
        let timing = |name| {
            steps.split(',').find_map(|step| {
                let (label, duration) = step.split_once(':')?;
                (label == name).then_some(duration)
            })
        };
        assert!(
            timing("git_policy").unwrap().ends_with("ms(running)"),
            "{warning}"
        );
        assert!(
            timing("profile_paths").unwrap().ends_with("ms"),
            "{warning}"
        );
        assert_eq!(timing("profile_git_helpers"), Some("1"), "{warning}");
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
            // The checks list this session's task records, and other tests
            // that run at the same time use the same session name.
            config.storage_dir = Some(dir.path().join("storage"));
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
                custody_identity: None,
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
        let give_up = Instant::now() + Duration::from_secs(15);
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
        let task_id = response.data["task_id"].as_str().unwrap();
        let output = response.data["output"].as_str().unwrap();
        assert!(output.contains("It has run for 0.5s."), "{response:?}");
        assert!(
            output.starts_with(&format!("The wait ended; the command is still running in the background as {task_id}. A completion notice will bring the result.")),
            "{response:?}"
        );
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
        let deadline = Instant::now() + Duration::from_secs(15);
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
        let done = tokio::time::timeout(Duration::from_secs(30), replies.recv())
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
    async fn foreground_structured_output_reply(command: &str) -> ToolCallResult {
        let (_dir, root) = super::super::test_support::test_root("foreground-structured-output");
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
            |req, ctx| crate::commands::bash::handle(&req, ctx),
            json!({
                "command": command,
                "block_to_completion": true,
                "compressed": false,
                "structured_output": true,
            }),
        );
        let result = tokio::time::timeout(Duration::from_secs(10), replies.recv())
            .await
            .expect("foreground reply timed out")
            .expect("completion channel closed")
            .result
            .expect("foreground call did not return a result");
        assert!(result.response.success, "{}", result.text);
        assert_eq!(
            result.response.data["status"], "completed",
            "{}",
            result.text
        );
        assert_eq!(result.response.data["exit_code"], 0);
        result
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_foreground_structured_output_excludes_task_line() {
        let result = foreground_structured_output_reply("printf ok").await;
        assert!(result.text.contains("[task bash-"), "{}", result.text);
        let structured = &result.response.data["structured_output"];
        assert_eq!(structured["output"], "ok");
        assert_eq!(structured["truncated"], false);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn bash_foreground_structured_output_survives_display_cap() {
        let result = foreground_structured_output_reply("printf 'BEGIN%060000dEND' 0").await;
        assert_eq!(result.response.data["truncated"], true);
        assert!(result.text.contains("[task bash-"));
        let structured = &result.response.data["structured_output"];
        let output = structured["output"]
            .as_str()
            .expect("terminal Subc reply missing structured output");
        assert_eq!(output.len(), 60_008);
        assert!(output == format!("BEGIN{}END", "0".repeat(60_000)));
        assert_eq!(structured["truncated"], false);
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
                WaitLimitCaller::Primary,
                false,
                BashHintNames::CATALOG,
                &Executor::new(),
                &root,
                &JobCancellation::new(),
                true,
                receipt.startup_step_snapshot().current(),
                false,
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
    async fn agent_history_routes_shell_rewrites_and_deletes_on_one_project() {
        use crate::backup::namespace::{with_request_harness, AgentHistory, Namespace};
        use crate::harness::Harness;

        crate::commands::register_shell_handlers();
        let (dir, root) = super::super::test_support::test_root("routed-history");
        let path = root.as_path().join("notes.txt");
        std::fs::write(&path, "before\n").unwrap();
        let storage = dir.path().join("storage");
        std::fs::create_dir(&storage).unwrap();
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| {
            config.project_root = Some(root.as_path().into());
            config.storage_dir = Some(storage.clone());
            config.experimental_bash_rewrite = true;
            config.sandbox.profile.head = crate::config::SandboxMode::Off;
        });
        ctx.backup()
            .lock()
            .set_storage_dir_for_harness(storage.clone(), Harness::Runner);
        ctx.set_db(Arc::new(crate::db::DbMutex::new(
            crate::db::open(&storage.join("aft.db")).unwrap(),
        )));
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx.clone());
        let mut deletions = Vec::new();
        for (harness, kind, expected) in [
            ("pi", Some("worker"), "pi"),
            ("opencode", None, "opencode"),
            ("pi", Some("head"), "agent"),
        ] {
            let mut identity = super::super::route_test_fixtures::route_identity_with_harness(
                &root,
                DEADLINE_SESSION,
                BindTrust::FirstParty,
                harness,
            );
            if let Some(kind) = kind {
                Arc::get_mut(&mut identity.0).unwrap().scope = Some(serde_json::from_value(json!({
                    "owner":{"kind":"reserved", "module_id":"prefrontal"}, "ref":kind, "scope_epoch":1,
                    "kind":kind, "owner_authorized":true, "attributes":{"agent_id":"head-agent"}
                })).unwrap());
            }
            let mut rx = {
                let _route =
                    super::super::secret_consent::SecretIdentityGuard::install(identity.clone());
                deadline_test_call_owned(
                    &executor,
                    &root,
                    prompt_rewrite_stub,
                    json!({"command":"unused"}),
                    Instant::now(),
                    false,
                )
            };
            let done = tokio::time::timeout(Duration::from_secs(10), rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(
                done.response_for_test().success,
                "{:?}",
                done.response_for_test()
            );
            let deleted = root.as_path().join(format!("delete-{expected}.txt"));
            std::fs::write(&deleted, "deleted\n").unwrap();
            let request: RawRequest = serde_json::from_value(
                json!({"id":"delete", "command":"delete_file", "session_id":DEADLINE_SESSION, "file":deleted}),
            )
            .unwrap();
            let outcome = super::super::tool_dispatch::dispatch_delete_with_history(
                &identity, &ctx, &ctx, request, false,
            );
            let crate::response_finalize::DispatchOutcome::Immediate(response) = outcome else {
                panic!("a backed-up delete must not detach");
            };
            assert!(response.success, "{response:?}");
            assert!(!deleted.exists());
            deletions.push((expected, deleted));
        }

        let assert_bucket = |bucket: &str| {
            let store = ctx.backup().lock();
            assert_eq!(
                store.try_history(DEADLINE_SESSION, &path).unwrap().len(),
                usize::from(bucket != "runner"),
                "append history in {bucket}"
            );
            for (expected, path) in &deletions {
                assert_eq!(
                    store.try_history(DEADLINE_SESSION, path).unwrap().len(),
                    usize::from(bucket == *expected),
                    "delete history in {bucket} for {path:?}"
                );
            }
        };
        for harness in ["pi", "opencode", "runner"] {
            with_request_harness(harness, || assert_bucket(harness));
        }
        let read = AgentHistory::for_alias(&storage, "head-agent", false).unwrap();
        let native = Namespace::native(&Harness::Pi, DEADLINE_SESSION);
        read.run(&native, true, || assert_bucket("agent"));

        let undo_append = || {
            ctx.backup()
                .lock()
                .restore_latest(DEADLINE_SESSION, &path)
                .unwrap();
        };
        read.run(&native, false, undo_append);
        with_request_harness("opencode", undo_append);
        with_request_harness("pi", undo_append);
        assert_eq!(std::fs::read(&path).unwrap(), b"before\n");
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
                if worker_session {
                    assert!(
                        result.text.contains("still running after 1.5s"),
                        "{mode}: {}",
                        result.text
                    );
                    assert!(result.text.contains("it was not killed"), "{}", result.text);
                } else {
                    assert!(
                        result.text.contains(
                            "The wait ended; the command is still running in the background"
                        ),
                        "{mode}: {}",
                        result.text
                    );
                    assert!(
                        result
                            .text
                            .contains("A completion notice will bring the result."),
                        "{mode}: {}",
                        result.text
                    );
                }
                assert!(
                    result.text.contains("AFT kills this task at "),
                    "{}",
                    result.text
                );
                let expected = if worker_session {
                    "(its current deadline). Keep watching to extend it"
                } else {
                    "its default background limit"
                };
                assert!(result.text.contains(expected), "{}", result.text);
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
            // Forward slashes keep the release path usable in Git Bash on Windows.
            let release = releases.0[index].to_string_lossy().replace('\\', "/");
            let command = crate::test_gate::gate(&format!("'{release}'"), "sleep 0.01");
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
        assert_deferred_wait_entrypoint("sleep 2", None).await;
    }

    pub(super) async fn assert_deferred_wait_entrypoint(
        command: &str,
        release: Option<&std::path::Path>,
    ) {
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 2,
            read_cap: 1,
            actor_cap: 1,
            heavy_permits: 1,
            drr_quantum: 1,
        }));
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (completion_tx, mut completion_rx) = mpsc::channel(4);
        let (poll_touch_tx, _poll_touch_rx) = mpsc::channel(16);
        let (_dir, root) = super::super::test_support::test_root("bash-wait-lock");
        executor.register_actor(root.clone(), super::super::test_support::test_ctx());
        let hang_timeout = Duration::from_secs(120);
        let _no_task_locks = aft_engine::test_bridge::bash_remote::bash_background::registry::forbid_task_state_locks_for_test();

        submit_deferred_bash(
            false,
            &executor,
            &completion_tx,
            &poll_touch_tx,
            &metrics,
            running_bash_stub,
            root.clone(),
            root.as_path().to_path_buf(),
            "session-lock".to_string(),
            "wait-lock".to_string(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            Flags::new(false, Priority::Passive, false),
            PROTOCOL_VERSION,
            json!({
                "command": command,
                "wait": true,
                // Only catch hangs: loaded Windows runners can spend the old
                // 10-second budget starting Git Bash, before `sleep 2` runs.
                // Frame-loop responsiveness is checked independently below.
                "timeout": hang_timeout.as_millis() as u64,
            }),
            crate::subc_format::FormatContext::default(),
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

        drop(completion_tx);
        // Require a real deferred wait before releasing a gated command. Its
        // terminal reply below also requires the wait's observation/poll path.
        tokio::time::timeout(hang_timeout, async {
            while metrics
                .deferred_bash_waits_in_flight
                .load(Ordering::Relaxed)
                < 1
            {
                tokio::select! {
                    _ = completion_rx.recv() => panic!(
                        "bash completed before the deferred wait entered"
                    ),
                    _ = tokio::time::sleep(Duration::from_millis(5)) => {}
                }
            }
        })
        .await
        .expect("bash startup hung before the deferred wait entered");
        if let Some(release) = release {
            std::fs::write(release, b"release").unwrap();
        }

        // Wait for the completion event, not a second deadline that also charges
        // Windows shell startup and persistence against the frame-loop test.
        // The command's hard kill still bounds execution; require a normal exit
        // below so a hung command cannot pass merely by timing out.
        let completion = completion_rx.recv().await.expect("deferred completion");
        let response = completion.result.expect("terminal bash result").response;
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "completed", "{response:?}");
        assert_eq!(response.data["exit_code"], 0, "{response:?}");
    }
}

#[cfg(all(test, unix))]
mod run_tests {
    use super::*;
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;

    async fn run(command: &str, timeout: u64, deadline: Option<Instant>) -> Value {
        run_with_scope(
            command,
            timeout,
            super::super::run_scope::RunScope::for_test(deadline),
            1,
            super::grant_path_tests::running_bash_stub,
        )
        .await
        .data
    }

    async fn run_with_scope(
        command: &str,
        timeout: u64,
        scope: Arc<super::super::run_scope::RunScope>,
        expected_tasks: usize,
        dispatch: DispatchFn,
    ) -> Response {
        let (_dir, root) = super::super::test_support::test_root("run-bash-lifetime");
        let ctx = super::super::test_support::test_ctx();
        ctx.update_config(|config| config.foreground_wait_window_ms = 10);
        let executor = Arc::new(Executor::new());
        executor.register_actor(root.clone(), ctx);
        let metrics = Arc::new(DispatchPathMetrics::new());
        let (completion_tx, mut completion_rx) = mpsc::channel(8);
        let (touch_tx, _touch_rx) = mpsc::channel(8);
        submit_deferred_bash(
            false,
            &executor,
            &completion_tx,
            &touch_tx,
            &metrics,
            dispatch,
            root.clone(),
            root.as_path().into(),
            "run-session".into(),
            "run-call".into(),
            RouteChannel {
                channel: 1,
                epoch: 1,
            },
            1,
            control_flags(),
            PROTOCOL_VERSION,
            json!({"command":command,"timeout":timeout}),
            crate::subc_format::FormatContext::default(),
            BashWaitCancel {
                keepalive: None,
                speech_seed: None,
                run_scope: Some(scope),
                scope: None,
                late_results: false,
                ledger_carrier: None,
                connection: PersistentCancelSignal::new(),
                route: PersistentCancelSignal::new(),
                drain: drain::ModuleDrainWindow::default(),
            },
            BindTrust::FirstParty,
            AuthenticatedPrincipal::FirstParty,
            None,
            None,
            None,
            None,
            None,
            false,
            false,
            false,
            false,
            super::super::remote_policy::RemoteSource::None,
            Instant::now(),
        );
        let done = tokio::time::timeout(Duration::from_secs(30), completion_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let response = done.response_for_test();
        let ctx = executor.actor_context(&root).unwrap();
        let tasks = ctx.bash_background().list(0);
        assert_eq!(tasks.len(), expected_tasks, "{response:?}");
        for task in &tasks {
            assert!(
                task.info.status.is_terminal(),
                "no background promotion: {task:?}"
            );
        }
        if let Some(task) = response.data.get("task_id").and_then(Value::as_str) {
            if let Some(path) = ctx.bash_background().task_json_path(task, "run-session") {
                let persisted: Value =
                    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
                assert_eq!(
                    persisted["notify_on_completion"], false,
                    "promotion enables background completion delivery: {persisted}"
                );
            }
        }
        copy_response(response)
    }

    #[tokio::test]
    async fn run_scoped_foreground_timeout_never_promotes() {
        let response = run("sleep 30", 150, None).await;
        assert_eq!(response["status"], "timed_out", "{response:?}");
        assert_eq!(response["exit_code"], 124);
    }

    #[tokio::test]
    async fn run_scoped_foreground_outlives_wait_window_without_promotion() {
        let started = Instant::now();
        let response = run("sleep 0.2; printf done", 5000, None).await;
        assert!(started.elapsed() >= Duration::from_millis(150));
        assert_eq!(response["status"], "completed", "{response:?}");
    }

    #[tokio::test]
    async fn run_available_budget_reaches_spawn_and_kills_at_deadline() {
        // Keep 200 ms available when the executor constrains the command,
        // regardless of queue time. The real child must receive that timeout
        // and return exit 124 instead of being promoted or running for 5 s.
        let started = Instant::now();
        let scope = super::super::run_scope::RunScope::for_test_with_clock(
            Some(started + Duration::from_millis(200)),
            Some(started),
        );
        let response = run_with_scope("sleep 30", 5000, scope, 1, budgeted_bash_stub).await;
        assert!(response.success, "{response:?}");
        assert_eq!(response.data["status"], "timed_out", "{response:?}");
        assert_eq!(response.data["exit_code"], 124);
    }

    #[tokio::test]
    async fn run_budget_expired_before_spawn_refuses_without_a_task() {
        let deadline = Instant::now() + Duration::from_millis(200);
        let scope =
            super::super::run_scope::RunScope::for_test_with_clock(Some(deadline), Some(deadline));
        let response = run_with_scope("sleep 30", 5000, scope, 0, budgeted_bash_stub).await;
        assert!(!response.success, "{response:?}");
        assert_eq!(response.data["code"], "run_deadline_expired");
        assert_eq!(
            response.data["message"],
            "the codemode run's time budget has expired"
        );
        assert!(response.data.get("status").is_none(), "{response:?}");
        assert!(response.data.get("exit_code").is_none(), "{response:?}");
    }

    fn budgeted_bash_stub(req: RawRequest, ctx: &AppContext) -> Response {
        let params = req.params.get("params").unwrap_or(&req.params);
        assert_eq!(
            params["timeout"], 200,
            "spawn must receive the available run budget"
        );
        super::grant_path_tests::running_bash_stub(req, ctx)
    }
}

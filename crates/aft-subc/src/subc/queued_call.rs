//! Executor lane selection and deadlines for queued tool calls.

use super::*;

pub(super) fn lane(
    executor: &Executor,
    root: &ProjectRootId,
    name: &str,
    arguments: &Value,
) -> Lane {
    lane_for(name, arguments, || {
        executor.try_actor_context(root).flatten()
    })
}

fn lane_for(
    name: &str,
    arguments: &Value,
    actor_context: impl FnOnce() -> Option<Arc<AppContext>>,
) -> Lane {
    use crate::data_layer::surfaces::DataCheckoutProbe;

    if matches!(name, "outline" | "zoom") && reads_only_urls(arguments) {
        return Lane::UrlFetch;
    }
    // An explicit path may select another checkout. Don't resolve paths or
    // open views on the transport thread just to pick an executor lane.
    if name != "search"
        || !arguments.is_object()
        || !arguments.get("path").is_none_or(Value::is_null)
    {
        return command_lane(name);
    }
    let Some(ctx) = actor_context() else {
        return Lane::HeavyInit;
    };
    let config = ctx.config();
    if config.indexes.trigram {
        if let Some(DataCheckoutProbe::Bound(checkout)) = ctx.probe_data_checkout() {
            // A session opened on a parent folder (one that holds several
            // repositories) has no checkout of its own, so the bound checkout
            // must be this root's. One left over from a different root or
            // index configuration counts as cold.
            if config.project_root.as_deref() == Some(checkout.root())
                && checkout.checkout().planes().callgraph == config.indexes.callgraph
                && checkout.search_views_are_warm(config.indexes.semantic)
            {
                return Lane::WarmSearch;
            }
        }
    }
    Lane::HeavyInit
}

/// Argument keys an outline or zoom call names a location under, at the top
/// level or in each entry of `batch` (or the older `targets`).
const LOCATION_KEYS: [&str; 5] = ["target", "url", "path", "filePath", "file"];

/// True when an outline or zoom call names at least one location and every
/// location it names is an http(s) URL. Such a call reads no file in the root
/// (see [`Lane::UrlFetch`]). Any other location, an `issue://` or `pr://`
/// target, or a value of an unexpected shape keeps the call on its usual lane.
fn reads_only_urls(arguments: &Value) -> bool {
    fn collect<'a>(value: &'a Value, locations: &mut Vec<&'a Value>) {
        match value {
            Value::Array(items) => locations.extend(items),
            other => locations.push(other),
        }
    }
    let Some(arguments) = arguments.as_object() else {
        return false;
    };
    let mut locations = Vec::new();
    for key in LOCATION_KEYS {
        if let Some(value) = arguments.get(key) {
            collect(value, &mut locations);
        }
    }
    for key in ["batch", "targets"] {
        let Some(entries) = arguments.get(key) else {
            continue;
        };
        let Some(entries) = entries.as_array() else {
            return false;
        };
        for entry in entries {
            let Some(entry) = entry.as_object() else {
                return false;
            };
            for key in LOCATION_KEYS {
                if let Some(value) = entry.get(key) {
                    collect(value, &mut locations);
                }
            }
        }
    }
    !locations.is_empty()
        && locations.iter().all(|location| {
            location
                .as_str()
                .is_some_and(aft_net::url_fetch::is_http_url)
        })
}

#[cfg(test)]
#[path = "search_queue_tests.rs"]
mod search_queue_tests;

#[cfg(test)]
#[path = "url_fetch_lane_tests.rs"]
mod url_fetch_lane_tests;

#[cfg(all(test, unix))]
#[tokio::test]
async fn bash_kill_wait_does_not_block_same_root_read() {
    use aft_engine::test_bridge::bash_remote::bash_background::registry::install_kill_signal_gate_for_test;

    let (_project, root) = test_support::test_root("bash-kill-lane");
    let storage = tempfile::tempdir().unwrap();
    let path = root.as_path().join("read-me.txt");
    std::fs::write(&path, "still readable\n").unwrap();
    let ctx = test_support::test_ctx();
    ctx.update_config(|config| config.project_root = Some(root.as_path().to_path_buf()));
    let executor = Executor::with_config(crate::executor::ExecutorConfig {
        pool_size: 4,
        read_cap: 2,
        actor_cap: 2,
        heavy_permits: 1,
        drr_quantum: 1,
    });
    assert!(executor.register_actor(root.clone(), Arc::clone(&ctx)));
    let session = "bash-kill-lane";
    let task_id = ctx
        .bash_background()
        .spawn(
            crate::sandbox_spawn::SpawnPlan::Unsandboxed,
            "sleep 60",
            session.into(),
            root.as_path().to_path_buf(),
            HashMap::new(),
            crate::bash_background::HardKill::Default,
            None,
            storage.path().to_path_buf(),
            8,
            true,
            false,
            Some(root.as_path().to_path_buf()),
        )
        .expect("start piped background task");
    let (waiting, release) = install_kill_signal_gate_for_test(&task_id);
    let kill = RawRequest {
        command: "bash_kill".into(),
        id: "kill".into(),
        session_id: Some(session.into()),
        lsp_hints: None,
        params: json!({ "task_id": task_id }),
    };
    let mut killed = executor.submit_async(
        root.clone(),
        lane(&executor, &root, &kill.command, &kill.params),
        kill.id.clone(),
        Box::new(move |ctx| crate::commands::bash_kill::handle(&kill, ctx)),
    );
    let deadline = Duration::from_secs(10);
    waiting
        .recv_timeout(deadline)
        .expect("kill reaches the signal gate and stays there until released");

    let read = RawRequest {
        command: "read".into(),
        id: "read".into(),
        session_id: Some(session.into()),
        lsp_hints: None,
        params: json!({ "file": path }),
    };
    let read = executor.submit_async(
        root.clone(),
        lane(&executor, &root, &read.command, &read.params),
        read.id.clone(),
        Box::new(move |ctx| crate::commands::read::handle_read(&read, ctx)),
    );
    // The channel gate, not the command's runtime, orders the two replies.
    // Release even if the read watchdog fires, so the task is cleaned up.
    let read_reply = tokio::time::timeout(deadline, read).await;
    let kill_still_waiting = matches!(killed.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    release.send(()).unwrap();
    let kill_reply = tokio::time::timeout(deadline, killed)
        .await
        .unwrap()
        .unwrap();
    let read_reply = read_reply
        .expect("same-root read must finish while bash_kill is still waiting")
        .unwrap();
    assert!(kill_still_waiting);
    assert!(read_reply.success, "{:?}", read_reply.data);
    assert!(read_reply.data.to_string().contains("still readable"));
    assert!(kill_reply.success, "{:?}", kill_reply.data);
    assert_eq!(kill_reply.data["status"], "killed");
}

impl PersistentCancelSignal {
    pub(super) fn cancel_once(&self) -> bool {
        if self.inner.cancelled.swap(true, Ordering::SeqCst) {
            return false;
        }
        self.inner.notify.notify_waiters();
        true
    }
}

#[derive(Clone)]
pub(super) struct AdmissionWait {
    route: RouteChannel,
    corr: u64,
    pub(super) meta: RequestFrameMeta,
    bare_name: String,
    pub(super) held_since: Instant,
    pub(super) stop_owner: Option<cortexkit_role_tool_provider::stop_session::SessionKey>,
    pub(super) unresolved_owner_at: Option<u64>,
}

impl AdmissionWait {
    pub(super) fn from_decoded(decoded: &DecodedFrame, bare_name: &str) -> Self {
        Self {
            route: route_key(decoded.frame.header.channel, decoded.frame.header.epoch),
            corr: decoded.frame.header.corr,
            meta: RequestFrameMeta {
                ver: decoded.frame.header.ver,
                flags: decoded.frame.header.flags,
                deadline: None,
            },
            bare_name: bare_name.to_owned(),
            held_since: decoded.phase_trace.received_at(),
            stop_owner: decoded.phase_trace.stop_owner().cloned(),
            unresolved_owner_at: None,
        }
    }

    pub(super) fn with_unresolved_owner(mut self, order: u64) -> Self {
        self.stop_owner = None;
        self.unresolved_owner_at = Some(order);
        self
    }

    pub(super) fn draining_frame(&self) -> Result<Frame, SubcError> {
        let response = drain::module_draining_response("admission", &self.bare_name);
        let error = ErrorBody::new(
            drain::MODULE_DRAINING_ERROR_CODE,
            response.data["message"]
                .as_str()
                .expect("drain response has a message"),
        )
        .with_detail(json!({"retryable": true}));
        Frame::build_with_version(
            self.meta.ver,
            FrameType::Error,
            self.meta.flags,
            self.route.channel,
            self.route.epoch,
            self.corr,
            serde_json::to_vec(&error).map_err(SubcError::Json)?,
        )
        .map_err(SubcError::FrameBuild)
    }

    /// The answer the call ledger holds for this request.
    pub(super) fn recorded_frame(
        &self,
        recorded: crate::db::call_ledger::RecordedFrame,
    ) -> Result<Frame, SubcError> {
        Frame::build_with_version(
            self.meta.ver,
            recorded.ty,
            self.meta.flags,
            self.route.channel,
            self.route.epoch,
            self.corr,
            recorded.body,
        )
        .map_err(SubcError::FrameBuild)
    }

    pub(super) fn released_frame(&self) -> Result<Frame, SubcError> {
        released_frame(self.route, self.corr, self.meta)
    }

    pub(super) fn released_frame_for_close(
        &self,
        attached_repeat: bool,
    ) -> Result<Frame, SubcError> {
        if attached_repeat {
            attached_repeat_released_frame(self.route, self.corr, self.meta)
        } else {
            self.released_frame()
        }
    }
}

pub(super) fn cancelled_frame(
    route: RouteChannel,
    corr: u64,
    request: RequestFrameMeta,
) -> Result<Frame, SubcError> {
    build_error_frame(
        request.ver,
        route.channel,
        route.epoch,
        corr,
        request.flags,
        "cancelled",
        "request cancelled",
    )
}

pub(super) fn released_frame(
    route: RouteChannel,
    corr: u64,
    request: RequestFrameMeta,
) -> Result<Frame, SubcError> {
    build_error_frame(
        request.ver,
        route.channel,
        route.epoch,
        corr,
        request.flags,
        "route_released",
        "route released before execution; the tool did not run",
    )
}

/// Route close for an attached repeat: the call keeps running, so the reply
/// must not claim the tool did not run. The code stays `route_released`.
pub(super) fn attached_repeat_released_frame(
    route: RouteChannel,
    corr: u64,
    request: RequestFrameMeta,
) -> Result<Frame, SubcError> {
    build_error_frame(
        request.ver,
        route.channel,
        route.epoch,
        corr,
        request.flags,
        "route_released",
        "this request stopped waiting; the call itself was not affected",
    )
}

pub(super) async fn close_admissions(
    route: RouteChannel,
    writer: &WriterSender,
    metrics: &DispatchPathMetrics,
    ledger: Option<&tool_provider::LedgerEdge>,
    runs: Option<&run_scope::RunScopes>,
) -> Result<(), SubcError> {
    for frame in metrics.step_order.close_route(route)? {
        send_reliable_writer_frame(writer, metrics, frame, "released step call").await?;
    }
    if let Some(ledger) = ledger {
        ledger.close_route(route, writer, metrics).await?;
    }
    if let Some(runs) = runs {
        runs.close_route(route, writer, metrics).await?;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug)]
pub struct Deadline {
    at: Instant,
    received_at: Instant,
    unix_ms: u64,
}

impl Deadline {
    pub(super) fn from_envelope(received_at: Instant, body: &Value) -> Option<Self> {
        let unix_ms = body.get("deadline_ms")?.as_u64()?;
        let now = Instant::now();
        let wall = crate::bash_background::persistence::unix_millis();
        Some(Self {
            at: now
                .checked_add(Duration::from_millis(unix_ms.saturating_sub(wall)))
                .unwrap_or(now),
            received_at,
            unix_ms,
        })
    }

    pub(super) fn at(self) -> Instant {
        self.at
    }

    pub(super) fn after_permission_wait(self, elapsed: Duration) -> Self {
        Self {
            at: self.at + elapsed,
            ..self
        }
    }

    fn expired(self) -> bool {
        Instant::now() >= self.at
    }

    pub(super) fn log_drop(self, tool: &str, reason: &str) {
        log::warn!(
            "queued tool_call dropped name={tool:?} reason={reason} queue_ms={} deadline_ms={}",
            self.received_at.elapsed().as_millis(),
            self.unix_ms,
        );
    }
}

pub(super) fn guard(
    deadline: Option<Deadline>,
    tool: &str,
    request_id: String,
    job: crate::context::ExecutorJob,
) -> crate::context::ExecutorJob {
    let tool = tool.to_owned();
    Box::new(move |ctx| {
        if let Some(deadline) = deadline.filter(|deadline| deadline.expired()) {
            deadline.log_drop(&tool, "client_deadline");
            return Response::error(
                request_id,
                "deadline_exceeded",
                "client deadline passed before execution; the tool did not run",
            );
        }
        job(ctx)
    })
}

pub(super) fn release_route(
    active: &ActiveToolCalls,
    executor: &Executor,
    route: RouteChannel,
    deferred: &PendingSubcResponses,
) -> Vec<(u64, RequestFrameMeta)> {
    // The pending-response path sends deferred calls' final responses, even if
    // their continuation's cancellation token still says pending. Leave those
    // calls to that path so route release cannot send a second terminal.
    let deferred: HashSet<_> = deferred
        .entries
        .iter()
        .filter(|entry| entry.route == route)
        .map(|entry| entry.corr)
        .collect();
    let mut calls = active.lock().unwrap_or_else(|e| e.into_inner());
    let mut terminals = Vec::new();
    calls.retain(|(call_route, corr), call| {
        if *call_route != route
            || call.answering
            || matches!(call.detach_policy, RouteDetachPolicy::ReplyCustody | RouteDetachPolicy::PersonalPending | RouteDetachPolicy::PersonalApproved)
            || deferred.contains(corr)
        {
            return true;
        }
        if executor.cancel_job_before_execution(&call.root_id, &call.cancellation)
            == PreExecutionCancelOutcome::AlreadyStarted
        {
            return true;
        }
        if let Some(deadline) = call.request.deadline {
            deadline.log_drop(&call.tool, "route_released");
        } else {
            log::warn!(
                "queued tool_call dropped name={:?} reason=route_released queue_ms={} deadline_ms=none",
                call.tool, call.started_at.elapsed().as_millis(),
            );
        }
        terminals.push((*corr, call.request));
        false
    });
    terminals
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

    static EXECUTED: AtomicBool = AtomicBool::new(false);

    fn dispatch(request: RawRequest, _: &AppContext) -> Response {
        EXECUTED.store(true, Ordering::SeqCst);
        Response::success(request.id, json!({"text": "ran"}))
    }

    #[tokio::test]
    async fn queued_call_deadline_skips_execution_and_sends_one_terminal_but_live_call_runs() {
        for expired in [true, false] {
            EXECUTED.store(false, Ordering::SeqCst);
            let (dir, root) = test_support::test_root("queued-deadline");
            let file = dir.path().join("source.txt");
            std::fs::write(&file, "hello").unwrap();
            let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
                pool_size: 2,
                actor_cap: 1,
                read_cap: 1,
                ..Default::default()
            }));
            executor.register_actor(root.clone(), test_support::test_ctx());
            let (started, running) = oneshot::channel();
            let (release, held) = std::sync::mpsc::channel();
            let blocker = executor.submit_async(
                root.clone(),
                Lane::Mutating,
                "blocker".into(),
                Box::new(move |_| {
                    let _ = started.send(());
                    let _ = held.recv();
                    Response::success("blocker", json!({}))
                }),
            );
            running.await.unwrap();
            let deadline_ms = crate::bash_background::persistence::unix_millis()
                + if expired { 100 } else { 60_000 };
            let frame = Frame::build(
                FrameType::Request,
                control_flags(),
                41,
                1,
                7,
                serde_json::to_vec(
                    &json!({"name":"read", "deadline_ms":deadline_ms, "arguments":{"path":file}}),
                )
                .unwrap(),
            )
            .unwrap();
            let (writer, mut replies) = mpsc::channel(8);
            let (bash_tx, _bash_rx) = mpsc::channel(8);
            let (touch_tx, _touch_rx) = mpsc::channel(8);
            let (entries, _deferred_rx) = mpsc::unbounded_channel();
            let deferred = DeferredResponseSender {
                entries,
                wake: Default::default(),
            };
            let active = Arc::default();
            handle_tool_call(
                &writer,
                &frame,
                None,
                None,
                PhaseTrace::new(Instant::now()),
                &HashMap::from([(
                    route_key(41, 1),
                    test_support::route_identity(&root, "deadline-test"),
                )]),
                &HashMap::new(),
                &ReclaimedRoutes::default(),
                &mut HashMap::new(),
                &executor,
                &active,
                &Arc::new(PendingDeferredSetups::default()),
                &Arc::new(Notify::new()),
                &PersistentCancelSignal::new(),
                &bash_tx,
                &touch_tx,
                &Arc::new(DispatchPathMetrics::new()),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut 1,
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                dispatch,
                &deferred,
                false,
                1024 * 1024,
                &drain::ModuleDrainWindow::default(),
                None,
            )
            .await
            .unwrap();
            assert!(
                !active.lock().unwrap().is_empty(),
                "call must really be queued"
            );
            if expired {
                tokio::time::sleep(Duration::from_millis(
                    deadline_ms.saturating_sub(crate::bash_background::persistence::unix_millis())
                        + 1,
                ))
                .await;
            }
            release.send(()).unwrap();
            blocker.await.unwrap();
            let reply = tokio::time::timeout(Duration::from_secs(30), replies.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(reply.header.ty, FrameType::Response);
            assert_eq!(reply.header.corr, 7);
            let body: Value = serde_json::from_slice(&reply.body).unwrap();
            assert_eq!(EXECUTED.load(Ordering::SeqCst), !expired, "{body}");
            assert_eq!(body["structuredContent"]["success"], !expired, "{body}");
            if expired {
                assert_eq!(body["structuredContent"]["code"], "deadline_exceeded");
            }
            tokio::task::yield_now().await;
            assert!(active.lock().unwrap().is_empty());
            assert!(
                replies.try_recv().is_err(),
                "each request owes exactly one terminal"
            );
        }
    }

    #[tokio::test]
    async fn released_route_discards_queued_mutation_with_terminal_and_never_cancels_started_work()
    {
        let (_dir, root) = test_support::test_root("released-queue");
        let executor = Arc::new(Executor::with_config(crate::executor::ExecutorConfig {
            pool_size: 2,
            actor_cap: 1,
            ..Default::default()
        }));
        executor.register_actor(root.clone(), test_support::test_ctx());
        let (started, running) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let blocker = executor.submit_async(
            root.clone(),
            Lane::Mutating,
            "blocker".into(),
            Box::new(move |_| {
                let _ = started.send(());
                let _ = held.recv();
                Response::success("blocker", json!({}))
            }),
        );
        running.await.unwrap();
        let route = route_key(41, 1);
        let active = Arc::default();
        let executed = Arc::new(AtomicBool::new(false));
        let probe = executed.clone();
        let queued = submit_active_tool_call(
            &executor,
            &active,
            route,
            7,
            None,
            root.clone(),
            Lane::Mutating,
            "queued-write".into(),
            RouteDetachPolicy::RetainForReplay,
            "write",
            test_support::test_request_meta(),
            Box::new(move |_| {
                probe.store(true, Ordering::SeqCst);
                Response::success("write", json!({}))
            }),
        );
        let (writer, mut replies) = mpsc::channel(8);
        let mut routes =
            HashMap::from([(route, test_support::route_identity(&root, "release-test"))]);
        teardown_installed_route(
            &writer,
            None,
            None,
            &DispatchPathMetrics::new(),
            &executor,
            route,
            "Goodbye",
            true,
            None,
            &mut HashMap::from([(41, 1)]),
            &mut routes,
            &mut HashMap::new(),
            &mut RootChannels::from(HashMap::from([(root.clone(), HashSet::from([route]))])),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &mut HashMap::new(),
            &active,
            &mut PendingSubcResponses::default(),
            &mut HashMap::new(),
            &mut RetryBuffer::new(),
            &mut PushBuffer::default(),
            &mut SessionIdentities::default(),
            &Arc::new(Notify::new()),
            1024 * 1024,
            None,
            &RouteDeliverySessions::default(),
        )
        .await
        .unwrap();
        let terminal = replies.recv().await.unwrap();
        assert_eq!(terminal.header.ty, FrameType::Error);
        assert_eq!(terminal.header.corr, 7);
        assert!(!queued.await.unwrap().success);
        release.send(()).unwrap();
        blocker.await.unwrap();
        assert!(!executed.load(Ordering::SeqCst));
        assert!(replies.try_recv().is_err());

        let (started, running) = oneshot::channel();
        let (release, held) = std::sync::mpsc::channel();
        let mutation = submit_active_tool_call(
            &executor,
            &active,
            route,
            8,
            None,
            root,
            Lane::Mutating,
            "started-write".into(),
            RouteDetachPolicy::RetainForReplay,
            "write",
            test_support::test_request_meta(),
            Box::new(move |_| {
                let _ = started.send(());
                let _ = held.recv();
                assert!(!crate::executor::current_job_cancelled());
                Response::success("write", json!({}))
            }),
        );
        running.await.unwrap();
        assert!(
            release_route(&active, &executor, route, &PendingSubcResponses::default()).is_empty()
        );
        release.send(()).unwrap();
        assert!(mutation.await.unwrap().success);
    }
}

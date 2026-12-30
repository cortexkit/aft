use super::*;
use crate::subc::{access_grants, consent, secret_consent, stop_session};
use futures_util::FutureExt as _;

#[cfg(any(test, feature = "test-hooks"))]
#[derive(Default)]
pub struct DenialHandoffGate {
    pub ready: Notify,
    pub release: Notify,
    pub done: Notify,
    pub terminal: StdMutex<Option<bool>>,
}

#[cfg(any(test, feature = "test-hooks"))]
tokio::task_local! {
    pub static TEST_DENIAL_HANDOFF: Arc<DenialHandoffGate>;
}

#[cfg(all(any(test, feature = "test-hooks"), unix))]
tokio::task_local! {
    static TEST_BASH_TIMING: Arc<BashTimingForTest>;
}

#[cfg(all(feature = "test-hooks", unix))]
pub struct ProgramReplyWindowForTest(Arc<BashTimingForTest>);

#[cfg(all(feature = "test-hooks", unix))]
impl ProgramReplyWindowForTest {
    pub fn new() -> Self {
        Self(BashTimingForTest::new(Instant::now()))
    }

    pub async fn scope<F: std::future::Future>(&self, call: F) -> F::Output {
        TEST_BASH_TIMING.scope(self.0.clone(), call).await
    }

    pub async fn armed(&self) {
        self.0.reply.armed.notified().await;
    }

    pub fn expire(&self) {
        self.0.reply.fire.notify_one();
    }

    pub async fn expire_startup_after_registration(&self) -> String {
        self.0.committed.notified().await;
        self.0.startup.fire.notify_one();
        self.0.task_id.lock().unwrap().take().unwrap()
    }

    pub fn hold_startup_response(response: &Response) {
        if let Some(task) = response.data["task_id"]
            .as_str()
            .filter(|_| response.success)
        {
            let timing = BASH_TIMING_FOR_TEST.with(|slot| slot.borrow().clone().unwrap());
            *timing.task_id.lock().unwrap() = Some(task.to_owned());
            timing.committed.notify_one();
            BashTimingForTest::wait(&timing.result, "approved bash startup response");
        }
    }
}

#[cfg(all(feature = "test-hooks", unix))]
impl Drop for ProgramReplyWindowForTest {
    fn drop(&mut self) {
        BashTimingForTest::release(&self.0.result);
    }
}

/// Whether this launch follows an approval, so an earlier launch of the same
/// call may have saved a refusal. A program's first launch carries an empty
/// grant list; an approval of file access alone adds nothing to that list and
/// is found on the ask route instead.
pub(super) fn follows_approval(
    permissions_granted: Option<&[String]>,
    ask_route: &crate::access_policy::AskRoute,
) -> bool {
    permissions_granted.is_some_and(|granted| !granted.is_empty())
        || matches!(
            ask_route,
            crate::access_policy::AskRoute::Consent { once, .. } if !once.is_empty()
        )
}

/// Whether the person may have to allow the files that this remote run copies
/// back: they may go to a checkout outside the project, and the person's
/// setting is to be asked. Such a call is submitted as one that can wait for a
/// card. Whether it needs one is checked when it starts: only the disk tells
/// where a folder such as `~/other` or a link in the project leads, and nothing
/// here may wait for the disk.
pub(super) fn may_ask_about_returned_files(
    executor: &Executor,
    identity: &RouteIdentity,
    root: &ProjectRootId,
    arguments: &Value,
) -> bool {
    use crate::path_identity::normalize_path;
    let args = arguments.get("params").unwrap_or(arguments);
    let given = |name: &str| args.get(name).is_some_and(|value| !value.is_null());
    let Some(workdir) = args
        .get("workdir")
        .and_then(Value::as_str)
        .filter(|_| given("runon") && given("return_paths"))
    else {
        return false;
    };
    normalize_path(&identity.project_root.join(workdir)) != normalize_path(&identity.project_root)
        && matches!(identity.trust, BindTrust::FirstParty)
        && matches!(
            access_grants::ask_route(identity),
            crate::access_policy::AskRoute::Consent { .. }
        )
        // If the project is busy, assume that the person must be asked.
        && executor
            .try_actor_context(root)
            .flatten()
            .is_none_or(|ctx| {
                matches!(
                    ctx.config().file_access.outside_project,
                    crate::config::OutsideProject::AskToChange | crate::config::OutsideProject::Ask
                )
            })
}

/// Whether a call of an agent's own session, which can wait for a card, does so
/// only because of [`may_ask_about_returned_files`]. Such a call gets no shell
/// questions from that: its command is treated like any other of the session.
pub(super) fn waits_only_for_returned_files(arguments: &Value) -> bool {
    #[cfg(unix)]
    return !consent::password::requested(arguments);
    #[cfg(not(unix))]
    {
        let _ = arguments;
        true
    }
}

/// The refusal of a call that needs the person but can't be held for them.
fn consent_refusal(response: Response) -> Response {
    #[cfg(unix)]
    let response = consent::password::Plan::without_plan(response);
    response
}

/// Whether only the person's approval card may put this grant on a call.
fn from_card(grant: &str) -> bool {
    #[cfg(unix)]
    if consent::password::is_sudo_grant(grant) || consent::password::is_input_grant(grant) {
        return true;
    }
    grant.starts_with("esc_")
}

/// The grants an approved rerun carries. A first-party head without a run
/// owner answers the shell scanner's asks itself and retries with those
/// grants in its own arguments; they are kept beside the approved grants so
/// the rerun still passes the scanner. Password calls only carry grants from
/// the daemon. The initial caller cannot grant itself an exit from the sandbox.
/// Every other caller reruns with the approved grants alone.
pub(super) fn rerun_grants(
    approved: Vec<String>,
    args: &serde_json::Map<String, Value>,
    head: bool,
) -> Vec<String> {
    let mut grants = approved;
    #[cfg(unix)]
    let head = head
        && args.get("sudo").is_none_or(Value::is_null)
        && !aft_engine::local_secret::password_approval::is_input_command(
            args.get("command")
                .and_then(Value::as_str)
                .unwrap_or_default(),
        );
    if head {
        let own: Vec<String> = args
            .get("permissions_granted")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|grant| !from_card(grant) && !grants.iter().any(|g| g == grant))
            .map(str::to_owned)
            .collect();
        grants.extend(own);
    }
    grants
}

#[allow(clippy::too_many_arguments)]
pub(super) fn submit(
    identity: RouteIdentity,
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
    format_context: crate::subc_format::FormatContext,
    cancel: BashWaitCancel,
    bind_trust: BindTrust,
    spawn_principal: AuthenticatedPrincipal,
    edit_slot_survives: Option<bool>,
    call_key: Option<String>,
    schema_pin: Option<String>,
    repeat: Option<crate::run_tool_call::RepeatObservation>,
    worker_session: bool,
    worker_preset: bool,
    worker_jail: bool,
    server_completion: bool,
    remote_source: crate::subc::remote_policy::RemoteSource,
    reply_budget: crate::blocking_wait::ReplyBudget,
) {
    #[cfg(any(test, feature = "test-hooks"))]
    let handoff = TEST_DENIAL_HANDOFF.try_with(Clone::clone).ok();
    #[cfg(all(any(test, feature = "test-hooks"), unix))]
    let timing = TEST_BASH_TIMING.try_with(Clone::clone).ok();
    let executor = executor.clone();
    let completion_tx = completion_tx.clone();
    let poll_touch_tx = poll_touch_tx.clone();
    let metrics = metrics.clone();
    let initial_route = crate::access_policy::current_ask_route();
    let request = request_id.clone();
    let approval = metrics.held_bash_calls.register_approval(
        route,
        corr,
        stop_session::key_for_route(&identity),
        RequestFrameMeta {
            ver,
            flags,
            deadline: None,
        },
    );
    let held = consent::HeldCall {
        reply_deadline: consent::program_reply_deadline(),
        identity: identity.clone(),
        tool: "bash".into(),
        arguments: arguments.clone(),
        request_id: request_id.clone(),
        executor: executor.clone(),
        route,
        corr,
        active: Arc::default(),
        connection_cancel: cancel.connection.clone(),
        drain: cancel.drain.clone(),
        ledger_key: call_key
            .as_deref()
            .map(|key| crate::subc::tool_provider::LedgerEdge::key(&identity, key)),
        shell_claim: Some(approval.claim.clone()),
    };
    let panic_completion = (
        completion_tx.clone(),
        metrics.clone(),
        root.clone(),
        request_id.clone(),
    );
    let work = async move {
        let handed_off = Arc::new(AtomicBool::new(false));
        // Consent handles the reply body and may replace it with a refusal.
        // Keep the worker's display capture for the matching task reply only.
        let display_handoff = StdMutex::new(None);
        let launch = |ask_route: crate::access_policy::AskRoute, permissions: Vec<String>| {
            // The card can wait longer than the caller's first reply window.
            let approved_budget = if follows_approval(Some(&permissions), &ask_route) {
                crate::blocking_wait::ReplyBudget::new(Instant::now(), None)
            } else {
                reply_budget
            };
            let rx = approval.launch(|| {
                let (tx, rx) = mpsc::channel(2);
                let _scope =
                    crate::access_policy::scope_guard(Some(access_grants::call_scope(&identity)));
                let _grants = crate::access_policy::scope_grants_guard(
                    access_grants::scope_grants_denial(&identity),
                );
                let _identity = secret_consent::SecretIdentityGuard::install(identity.clone());
                let _ask = crate::access_policy::ask_route_guard(Some(ask_route));
                // The program's permission wait has its own budget. Startup
                // and command execution get their ordinary fresh reply window.
                let submit = || {
                    submit_deferred_bash(
                        handles_progress,
                        &executor,
                        &tx,
                        &poll_touch_tx,
                        &metrics,
                        dispatch,
                        root.clone(),
                        project_root.clone(),
                        session_id.clone(),
                        request_id.clone(),
                        route,
                        corr,
                        flags,
                        ver,
                        arguments.clone(),
                        format_context.clone(),
                        cancel.clone(),
                        bind_trust.clone(),
                        spawn_principal.clone(),
                        edit_slot_survives,
                        call_key.clone(),
                        schema_pin.clone(),
                        Some(permissions),
                        repeat.clone(),
                        worker_session,
                        worker_preset,
                        worker_jail,
                        server_completion,
                        remote_source.clone(),
                        approved_budget,
                    )
                };
                #[cfg(all(any(test, feature = "test-hooks"), unix))]
                with_bash_timing_for_test(timing.clone(), submit);
                #[cfg(not(all(any(test, feature = "test-hooks"), unix)))]
                submit();
                rx
            });
            let metrics = metrics.clone();
            let request_id = request_id.clone();
            let completion_tx = completion_tx.clone();
            let handed_off = handed_off.clone();
            let display_handoff = &display_handoff;
            async move {
                let mut rx = rx?;
                match rx.recv().await {
                    Some(done) => {
                        decrement_counted_channel(&metrics.bash_deferred_queued);
                        if let Some(result) = done.result {
                            *display_handoff.lock().unwrap() = done.display_handoff;
                            Some((result.response, result.text))
                        } else {
                            handed_off.store(true, Ordering::SeqCst);
                            let _ = send_counted_channel(
                                &completion_tx,
                                &metrics.bash_deferred_queued,
                                done,
                            )
                            .await;
                            None
                        }
                    }
                    None => Some((
                        Response::error(&request_id, "internal_error", "executor dropped"),
                        String::new(),
                    )),
                }
            }
        };
        let first = if matches!(bind_trust, BindTrust::Untrusted) {
            let command = arguments
                .get("params")
                .unwrap_or(&arguments)
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or_default();
            Some((
                Response::error_with_data(
                    &request,
                    crate::protocol::ERROR_PERMISSION_REQUIRED,
                    "bash command requires permission",
                    json!({"asks":[{
                        "kind":"bash", "patterns":[command], "always":[],
                    }]}),
                ),
                String::new(),
            ))
        } else {
            #[cfg(unix)]
            let pending = consent::sandbox_escape::resume_live_escape(&held).await;
            #[cfg(not(unix))]
            let pending = None;
            match pending {
                Some(pending) => Some(pending),
                None => launch(initial_route, Vec::new()).await,
            }
        };
        let Some(first) = first else {
            if !handed_off.load(Ordering::SeqCst) {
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
            }
            return;
        };
        let needs_permission = matches!(
            first.0.data["code"].as_str(),
            Some(
                crate::protocol::ERROR_PERMISSION_REQUIRED
                    | aft_engine::sandbox_spawn::sandbox_escape::REQUIRED_CODE
            )
        );
        #[cfg(unix)]
        let password_card = consent::password::Plan::from_response(&first.0).is_some();
        #[cfg(not(unix))]
        let password_card = false;
        // A program's question about a file has its own handling already.
        let file_card = identity.run_owner.is_none() && consent::requested_ask(&first.0).is_some();
        let needs_permission = needs_permission || password_card || file_card;
        // The held reply tells the caller that the result comes later. A
        // caller that never announced support for it would take it for the
        // command's result, so its request stays open while the card waits.
        let reply_held =
            call_key.is_some() && (!(password_card || file_card) || identity.held_reply);
        if needs_permission {
            if let Err(terminal_owned) = approval.wait_for_permission() {
                let result = (!terminal_owned).then(|| {
                    bash_result_from_response(
                        Response::error(
                            &request_id,
                            "request_cancelled",
                            "request cancelled before execution",
                        ),
                        &format_context,
                    )
                });
                send_bash_deferred_completion(
                    &completion_tx,
                    &metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root,
                    request_id,
                    result,
                    false,
                )
                .await;
                return;
            }
            metrics.step_order.shell_phase(
                route,
                corr,
                super::super::step_order::BashPhase::PermissionCard,
            );
        }
        metrics
            .held_bash_calls
            .insert_claim(route, corr, approval.claim.clone());
        if needs_permission && reply_held {
            if consent::persist_permission_hold(&held).await.is_err() {
                send_bash_deferred_completion(
                    &completion_tx,
                    &metrics,
                    route,
                    corr,
                    flags,
                    ver,
                    root,
                    request_id,
                    approval.claim_terminal().then_some(ToolCallResult {
                        response: consent_refusal(first.0),
                        text: first.1,
                    }),
                    false,
                )
                .await;
                return;
            }
            let _ = send_counted_channel(
                &completion_tx,
                &metrics.bash_deferred_queued,
                BashDeferredCompletion {
                    route,
                    corr,
                    flags,
                    ver,
                    root: root.clone(),
                    request_id: request_id.clone(),
                    result: None,
                    held_frame: None,
                    display_handoff: None,
                    fatal: false,
                    settles_hold: false,
                },
            )
            .await;
        }
        let result = consent::run_with_consent(held, first, launch).await;
        let refused = result.as_ref().is_some_and(|(_, text)| text.is_none());
        let result = result.map(|(response, text)| {
            let text = text.unwrap_or_else(|| {
                crate::subc_format::format_response_with_context("bash", &response, &format_context)
            });
            ToolCallResult { response, text }
        });
        let fatal = result
            .as_ref()
            .is_some_and(|result| note_fatal_panic_response(&result.response));
        if result.is_none() && handed_off.load(Ordering::SeqCst) {
            return;
        }
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(gate) = &handoff {
            gate.ready.notify_one();
            gate.release.notified().await;
        }
        // A stop that claimed this reply sends the terminal itself. Complete
        // the hold without a result so the receive loop only retires the wait.
        let mut result = result.filter(|_| approval.claim_terminal());
        if refused {
            if let (Some(result), Some(repeat), Some(ctx)) =
                (result.as_mut(), repeat, executor.actor_context(&root))
            {
                repeat.observe_shell_refusal(&ctx, &mut result.response, &mut result.text);
            }
        }
        let display_handoff = display_handoff.into_inner().unwrap().filter(|handoff| {
            result
                .as_ref()
                .is_some_and(|result| handoff.matches_reply(&result.response))
        });
        #[cfg(any(test, feature = "test-hooks"))]
        if let Some(gate) = &handoff {
            *gate.terminal.lock().unwrap() = Some(result.is_some());
            gate.done.notify_one();
        }
        let _ = send_counted_channel(
            &completion_tx,
            &metrics.bash_deferred_queued,
            BashDeferredCompletion {
                route,
                corr,
                flags,
                ver,
                root,
                request_id,
                result,
                held_frame: None,
                display_handoff,
                fatal,
                settles_hold: true,
            },
        )
        .await;
    };
    tokio::spawn(async move {
        if std::panic::AssertUnwindSafe(work)
            .catch_unwind()
            .await
            .is_err()
        {
            let (completion_tx, metrics, root, request_id) = panic_completion;
            let text = "the shell permission task panicked";
            let response = Response::error(&request_id, "actor_fatal", text);
            note_fatal_panic_response(&response);
            send_bash_deferred_completion(
                &completion_tx,
                &metrics,
                route,
                corr,
                flags,
                ver,
                root,
                request_id,
                Some(ToolCallResult {
                    response,
                    text: text.into(),
                }),
                true,
            )
            .await;
        }
    });
}

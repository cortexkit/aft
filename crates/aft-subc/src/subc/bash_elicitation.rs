//! Reverse requests to the host for bash permission and settlement of pending asks.

use super::*;

pub(super) mod reverse;

/// Host elicitation asks fail closed if the MCP facade does not answer promptly.
const BASH_ELICITATION_TIMEOUT: Duration = Duration::from_secs(60);
pub const BASH_ELICITATION_CREATE_METHOD: &str = "elicitation/create";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ReverseCorrKey {
    pub(super) route: RouteChannel,
    pub(super) corr: u64,
}

pub struct PendingBashAsk {
    pub(super) personal: Option<PersonalBashAsk>,
    pub(super) custody_identity: Option<RouteIdentity>,
    pub(super) handles_progress: bool,
    pub(super) route: RouteChannel,
    pub(super) tool_corr: u64,
    pub(super) tool_flags: Flags,
    pub(super) tool_ver: u8,
    pub(super) root: ProjectRootId,
    pub(super) project_root: PathBuf,
    pub(super) session_id: String,
    pub(super) spawn_principal: AuthenticatedPrincipal,
    pub(super) edit_slot_survives: Option<bool>,
    /// The consumer's `call_key`, already validated, for the task this call
    /// starts once the user allows it.
    pub(super) call_key: Option<String>,
    pub(super) request_id: String,
    pub(super) arguments: Value,
    pub(super) format_context: crate::subc_format::FormatContext,
    pub(super) cancel: bash::BashWaitCancel,
    pub(super) grants: Vec<String>,
    /// The call as the repeat breaker counts it, observed once the ask is
    /// allowed and the command answers.
    pub(super) repeat: Option<(
        std::sync::Weak<AppContext>,
        crate::run_tool_call::RepeatObservation,
    )>,
    /// The caller is a delegated worker session (the call body's flag).
    pub(super) worker_session: bool,
    /// The call selected the catalog's worker preset rather than a plugin flag.
    pub(super) worker_preset: bool,
    pub(super) reply_budget: crate::blocking_wait::ReplyBudget,
    pub(super) asked_at: Instant,
    pub(super) expires_at: Instant,
}

pub(super) struct PersonalBashAsk {
    pub(super) command: String,
    pub(super) harness: String,
    pub(super) shell: String,
    pub(super) headless_outside: bool,
    pub(super) current: u64,
    pub(super) remaining: VecDeque<(u64, personal_permissions::Question)>,
    pub(super) answered: bool,
}

pub(super) fn bash_elicitation_timeout() -> Duration {
    #[cfg(any(test, feature = "test-timing-hooks"))]
    {
        if let Ok(raw) = std::env::var("AFT_TEST_SUBC_BASH_ELICITATION_TTL_MS") {
            if let Ok(ms) = raw.parse::<u64>() {
                if ms > 0 {
                    return Duration::from_millis(ms);
                }
            }
        }
    }
    BASH_ELICITATION_TIMEOUT
}

pub(super) fn allocate_reverse_corr(
    pending_bash_asks: &HashMap<ReverseCorrKey, PendingBashAsk>,
    route: RouteChannel,
    next_corr: &mut u64,
) -> u64 {
    loop {
        let corr = *next_corr;
        *next_corr = (*next_corr).wrapping_add(1).max(1);
        if !pending_bash_asks.contains_key(&ReverseCorrKey { route, corr }) {
            return corr;
        }
    }
}

fn bash_permission_kind_label(kind: &crate::bash_permissions::PermissionKind) -> &'static str {
    match kind {
        crate::bash_permissions::PermissionKind::ExternalDirectory => "external directory",
        crate::bash_permissions::PermissionKind::Bash => "bash",
    }
}

fn bash_elicitation_patterns(asks: &[crate::bash_permissions::PermissionAsk]) -> Vec<String> {
    let mut patterns = Vec::new();
    let mut seen = HashSet::new();
    for ask in asks {
        for pattern in ask.patterns.iter().chain(ask.always.iter()) {
            if seen.insert(pattern.clone()) {
                patterns.push(pattern.clone());
            }
        }
    }
    patterns
}

fn bash_elicitation_message(
    command: &str,
    asks: &[crate::bash_permissions::PermissionAsk],
) -> String {
    let command = command.split_whitespace().collect::<Vec<_>>().join(" ");
    let patterns = bash_elicitation_patterns(asks);
    let pattern_text = if patterns.is_empty() {
        "no matched permission patterns".to_string()
    } else {
        patterns.join(", ")
    };
    let ask_kinds = asks
        .iter()
        .map(|ask| bash_permission_kind_label(&ask.kind))
        .collect::<HashSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    let mut message = if ask_kinds.is_empty() {
        format!("Allow bash command `{command}`? Matched patterns: {pattern_text}")
    } else {
        format!("Allow bash command `{command}`? Matched {ask_kinds} patterns: {pattern_text}")
    };
    for reason in asks.iter().filter_map(|ask| ask.reason.as_deref()) {
        message.push('\n');
        message.push_str(reason);
    }
    message
}

pub(super) fn bash_elicitation_request_body(
    command: &str,
    asks: &[crate::bash_permissions::PermissionAsk],
) -> Value {
    // Only a plugin that compares rules with the text of a line uses this field.
    let forwarded: Vec<_> = asks
        .iter()
        .cloned()
        .map(|mut ask| {
            ask.directories = None;
            ask
        })
        .collect();
    json!({
        "method": BASH_ELICITATION_CREATE_METHOD,
        "params": {
            "mode": "form",
            "message": bash_elicitation_message(command, asks),
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "decision": {
                        "type": "string",
                        "enum": ["allow", "deny"],
                        "description": "Choose allow to run this bash command once, or deny to block it."
                    }
                },
                "required": ["decision"],
                "additionalProperties": false
            },
            "_meta": {
                "aft": {
                    "tool": "bash",
                    "command": command,
                    "asks": forwarded
                }
            }
        }
    })
}

pub(super) fn build_bash_elicitation_request_frame(
    ver: u8,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    command: &str,
    asks: &[crate::bash_permissions::PermissionAsk],
) -> Result<Frame, SubcError> {
    build_request_frame(
        ver,
        route,
        corr,
        flags,
        &bash_elicitation_request_body(command, asks),
    )
}

pub(super) fn build_request_frame(
    ver: u8,
    route: RouteChannel,
    corr: u64,
    flags: Flags,
    body: &Value,
) -> Result<Frame, SubcError> {
    Frame::build_with_version(
        ver,
        FrameType::Request,
        flags,
        route.channel,
        route.epoch,
        corr,
        serde_json::to_vec(body).map_err(SubcError::Json)?,
    )
    .map_err(SubcError::FrameBuild)
}

pub(super) async fn send_question_cancel(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    ver: u8,
    flags: Flags,
    key: ReverseCorrKey,
) -> Result<(), SubcError> {
    let frame = Frame::build_with_version(
        ver,
        FrameType::Cancel,
        flags,
        key.route.channel,
        key.route.epoch,
        key.corr,
        Vec::new(),
    )
    .map_err(SubcError::FrameBuild)?;
    send_reliable_writer_frame(tx, metrics, frame, "withdraw permission question").await
}

pub(super) fn bash_elicitation_reply_is_allow(body: &[u8]) -> bool {
    let Ok(value) = serde_json::from_slice::<Value>(body) else {
        return false;
    };
    flat_bash_elicitation_reply_is_allow(&value) || mcp_bash_elicitation_reply_is_allow(&value)
}

fn flat_bash_elicitation_reply_is_allow(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    object.len() == 1 && object.get("decision").and_then(Value::as_str) == Some("allow")
}

fn mcp_bash_elicitation_reply_is_allow(value: &Value) -> bool {
    let Some(object) = value.as_object() else {
        return false;
    };
    if object.len() != 2 || object.get("action").and_then(Value::as_str) != Some("accept") {
        return false;
    }
    let Some(content) = object.get("content").and_then(Value::as_object) else {
        return false;
    };
    content.len() == 1 && content.get("decision").and_then(Value::as_str) == Some("allow")
}

#[allow(clippy::too_many_arguments)]
async fn settle_pending_bash_ask_denied(
    tx: &WriterSender,
    pending: PendingBashAsk,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    withdraw_personal_bash_question(tx, metrics, &pending).await;
    let response = pending.personal.as_ref().map(|personal| {
        if personal.harness == "pi" {
            if personal.headless_outside {
                return Response::error(&pending.request_id, "permission_denied", "Permission denied: outside access was denied.");
            }
            if personal.shell == "powershell" {
                return Response::error(&pending.request_id, "permission_denied", format!(
                    "Permission denied for this shell command: one or more of these parts was denied: `{}` (Permission denied: PowerShell command was denied). The parts are checked together, so one denied part denies the whole command; run the allowed parts in a separate call.",
                    personal.command,
                ));
            }
        }
        personal_permissions::declined(&pending.request_id, "run", &personal.command)
    });
    let repeat = pending
        .repeat
        .filter(|_| routes.contains_key(&pending.route) || pending.custody_identity.is_some());
    let completion = bash::bash_permission_terminal_completion(
        pending.route,
        pending.tool_corr,
        pending.tool_flags,
        pending.tool_ver,
        pending.root,
        pending.request_id,
        pending.format_context,
        response,
        repeat.and_then(|(ctx, repeat)| ctx.upgrade().map(|ctx| (ctx, repeat))),
    );
    bash::handle_bash_deferred_completion(
        tx,
        completion,
        (routes, pending.custody_identity.as_ref()),
        live_roots,
        route_bash_cancels,
        shutdown,
        metrics,
    )
    .await
}

pub(super) async fn withdraw_personal_bash_question(
    tx: &WriterSender,
    metrics: &DispatchPathMetrics,
    pending: &PendingBashAsk,
) {
    if let Some(personal) = pending
        .personal
        .as_ref()
        .filter(|personal| !personal.answered)
    {
        let key = ReverseCorrKey {
            route: pending.route,
            corr: personal.current,
        };
        let _ = send_question_cancel(tx, metrics, pending.tool_ver, pending.tool_flags, key).await;
    }
}

fn take_pending_bash_asks_for_route(
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    route: RouteChannel,
) -> Vec<PendingBashAsk> {
    let keys = pending_bash_asks
        .keys()
        .copied()
        .filter(|key| key.route == route)
        .collect::<Vec<_>>();
    keys.into_iter()
        .filter_map(|key| pending_bash_asks.remove(&key))
        .collect()
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn settle_pending_bash_asks_for_route(
    tx: &WriterSender,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    route: RouteChannel,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    for pending in take_pending_bash_asks_for_route(pending_bash_asks, route) {
        settle_pending_bash_ask_denied(
            tx,
            pending,
            routes,
            live_roots,
            route_bash_cancels,
            shutdown,
            metrics,
        )
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn settle_all_pending_bash_asks(
    tx: &WriterSender,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let pending = pending_bash_asks
        .drain()
        .map(|(_, pending)| pending)
        .collect::<Vec<_>>();
    for pending in pending {
        settle_pending_bash_ask_denied(
            tx,
            pending,
            routes,
            live_roots,
            route_bash_cancels,
            shutdown,
            metrics,
        )
        .await?;
    }
    Ok(())
}

/// Answers every pending permission ask with the retryable restart error when
/// the module starts draining. The host may never answer an ask, and each one
/// keeps its bash call open; the command has not run, so a retry is safe. A late
/// host reply finds no pending ask and is dropped.
#[allow(clippy::too_many_arguments)]
pub(super) async fn settle_pending_bash_asks_for_module_drain(
    tx: &WriterSender,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let pending = pending_bash_asks
        .drain()
        .map(|(_, pending)| pending)
        .collect::<Vec<_>>();
    for pending in pending {
        if pending.personal.is_some() {
            settle_pending_bash_ask_denied(
                tx,
                pending,
                routes,
                live_roots,
                route_bash_cancels,
                shutdown,
                metrics,
            )
            .await?;
            continue;
        }
        let completion = bash::bash_module_draining_completion(
            pending.route,
            pending.tool_corr,
            pending.tool_flags,
            pending.tool_ver,
            pending.root,
            pending.request_id,
            pending.format_context,
        );
        bash::handle_bash_deferred_completion(
            tx,
            completion,
            (routes, pending.custody_identity.as_ref()),
            live_roots,
            route_bash_cancels,
            shutdown,
            metrics,
        )
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn expire_pending_bash_asks(
    tx: &WriterSender,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let now = Instant::now();
    let expired = pending_bash_asks
        .iter()
        .filter_map(|(key, pending)| (pending.expires_at <= now).then_some(*key))
        .collect::<Vec<_>>();
    for key in expired {
        if let Some(pending) = pending_bash_asks.remove(&key) {
            log::debug!(
                "subc attach: bash elicitation request {} on route {} expired fail-closed",
                key.corr,
                pending.route
            );
            settle_pending_bash_ask_denied(
                tx,
                pending,
                routes,
                live_roots,
                route_bash_cancels,
                shutdown,
                metrics,
            )
            .await?;
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_bash_elicitation_reply(
    tx: &WriterSender,
    frame: &Frame,
    authorization_failed: bool,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    executor: &Arc<Executor>,
    shutdown: &Arc<Notify>,
    bash_deferred_tx: &mpsc::Sender<bash::BashDeferredCompletion>,
    bash_poll_touch_tx: &mpsc::Sender<ProjectRootId>,
    metrics: &Arc<DispatchPathMetrics>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    dispatch: DispatchFn,
) -> Result<(), SubcError> {
    let key = ReverseCorrKey {
        route: route_key(frame.header.channel, frame.header.epoch),
        corr: frame.header.corr,
    };
    let Some(mut pending) = pending_bash_asks.remove(&key) else {
        return Ok(());
    };

    // Replies, cancellation, and drain all remove the pending permission entry
    // before answering; only the first removal can send its tool terminal.
    // Only results returned through LedgerEdge::ready can set authorization_failed;
    // consumer-sent elicitation errors still take the ordinary denial path.
    if authorization_failed {
        let response = Response::error(
            &pending.request_id,
            "database_unavailable",
            tool_provider::AUTHORIZATION_FAILURE_MESSAGE,
        );
        let completion = bash::bash_permission_terminal_completion(
            pending.route,
            pending.tool_corr,
            pending.tool_flags,
            pending.tool_ver,
            pending.root,
            pending.request_id,
            pending.format_context,
            Some(response),
            None,
        );
        return bash::handle_bash_deferred_completion(
            tx,
            completion,
            (routes, pending.custody_identity.as_ref()),
            live_roots,
            route_bash_cancels,
            shutdown,
            metrics,
        )
        .await;
    }

    let mut allowed = frame.header.ty == FrameType::Response;
    if let Some(personal) = &mut pending.personal {
        allowed &= Instant::now() < pending.expires_at
            && if personal.headless_outside {
                personal_permissions::outside_reply_is_allow_on_pi(&frame.body)
            } else {
                personal_permissions::reply_is_allow(&frame.body)
            };
        personal.answered = Instant::now() < pending.expires_at;
        if allowed {
            let now = Instant::now();
            pending.reply_budget = pending
                .reply_budget
                .after_permission_wait(now - pending.asked_at);
            if let Some((corr, question)) = personal.remaining.pop_front() {
                personal.current = corr;
                personal.answered = false;
                personal.headless_outside = question.allow_without_screen(&personal.harness);
                pending.asked_at = now;
                pending.expires_at = now + personal_permissions::QUESTION_LIMIT;
                let ask = build_request_frame(
                    pending.tool_ver,
                    pending.route,
                    corr,
                    pending.tool_flags,
                    &question.body(pending.tool_corr, pending.call_key.as_deref()),
                )?;
                pending_bash_asks.insert(
                    ReverseCorrKey {
                        route: key.route,
                        corr,
                    },
                    pending,
                );
                return send_reliable_writer_frame(
                    tx,
                    metrics,
                    ask,
                    "personal shell permission question",
                )
                .await;
            }
        }
    } else {
        allowed &= bash_elicitation_reply_is_allow(&frame.body);
    }
    if allowed {
        if let Some(identity) = routes.get(&key.route).or(pending.custody_identity.as_ref()) {
            let personal = pending.personal.is_some();
            let _secret_identity = secret_consent::SecretIdentityGuard::install(identity.clone());
            let _grant_scope =
                crate::access_policy::scope_guard(Some(access_grants::call_scope(identity)));
            let _grants = crate::access_policy::scope_grants_guard(
                access_grants::scope_grants_denial(identity),
            );
            let ask_route = if personal {
                crate::access_policy::AskRoute::Elicitation { once: Vec::new() }
            } else {
                access_grants::ask_route(identity)
            };
            let _ask_route = crate::access_policy::ask_route_guard(Some(ask_route));
            bash::submit_deferred_bash(
                pending.handles_progress,
                executor,
                bash_deferred_tx,
                bash_poll_touch_tx,
                metrics,
                dispatch,
                pending.root,
                pending.project_root,
                pending.session_id,
                pending.request_id,
                pending.route,
                pending.tool_corr,
                pending.tool_flags,
                pending.tool_ver,
                pending.arguments,
                pending.format_context,
                pending.cancel,
                if personal {
                    identity.trust
                } else {
                    BindTrust::Untrusted
                },
                pending.spawn_principal,
                pending.edit_slot_survives,
                pending.call_key,
                // A permission-prompt resume carries no pin through the
                // pending ask; only the direct production caller passes one.
                None,
                Some(pending.grants),
                pending.repeat.map(|(_, repeat)| repeat),
                pending.worker_session,
                pending.worker_preset,
                access_grants::alfonso_worker(identity),
                identity.role == tool_provider::RouteRole::ToolProviderV1,
                // A call admitted through a permission prompt runs on a bind
                // without first-party trust; remote runs are not offered there.
                remote_policy::RemoteSource::None,
                pending.reply_budget,
            );
            return Ok(());
        }
        log::debug!(
            "subc attach: dropping allowed bash elicitation reply {} for unbound route {}",
            key.corr,
            pending.route
        );
    }

    settle_pending_bash_ask_denied(
        tx,
        pending,
        routes,
        live_roots,
        route_bash_cancels,
        shutdown,
        metrics,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn cancel_pending_bash_ask_for_tool_call(
    tx: &WriterSender,
    pending_bash_asks: &mut HashMap<ReverseCorrKey, PendingBashAsk>,
    route: RouteChannel,
    tool_corr: u64,
    routes: &HashMap<RouteChannel, RouteIdentity>,
    live_roots: &mut HashMap<ProjectRootId, RootMeta>,
    route_bash_cancels: &mut HashMap<RouteChannel, bash::RouteBashCancel>,
    shutdown: &Arc<Notify>,
    metrics: &DispatchPathMetrics,
) -> Result<(), SubcError> {
    let keys = pending_bash_asks
        .iter()
        .filter_map(|(key, pending)| {
            (key.route == route && pending.tool_corr == tool_corr).then_some(*key)
        })
        .collect::<Vec<_>>();
    for key in keys {
        if let Some(pending) = pending_bash_asks.remove(&key) {
            settle_pending_bash_ask_denied(
                tx,
                pending,
                routes,
                live_roots,
                route_bash_cancels,
                shutdown,
                metrics,
            )
            .await?;
        }
    }
    Ok(())
}

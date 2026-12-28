//! Let a worker's head answer its sandbox escape request before the person.
//!
//! With `sandbox.worker_escape_route` set to `head`, and only while the head's
//! sandbox level is looser than the worker's, AFT hands a worker's escape
//! request to Prefrontal before filing the person's card. The head can run the
//! command itself and send back what it saw, decline, or forward the request.
//! The head can never approve an escape: AFT does not run the worker's command
//! for it. AFT can file the ordinary card without a handoff only if it never
//! sent a head request, or if Prefrontal's refusal proves that it stored
//! nothing. Once the head may own the request, an unreadable or lost reply is
//! not a handoff, and neither is a refusal that can be temporary.
//!
//! The request key is the escape's call key, which survives an AFT restart in
//! the saved ask row, so a retried call finds the same request at Prefrontal.

use super::*;
use crate::config::SandboxWorkerEscapeRoute;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::AtomicBool;
use subc_client_rs::CatalogEntry;

/// Prefrontal lists this in its catalog entry when it serves the requests below.
pub const CAPABILITY: &str = "worker-escape/v1";
const ORCHESTRATOR: &str = "prefrontal";
const REQUEST: &str = "worker.escape_request";
const WAIT: &str = "worker.escape_wait";
const CANCEL: &str = "worker.escape_cancel";
// Stored in the ask row, never sent to either recipient.
const HEAD_OWNER: &str = "aft_worker_escape_head_owned";
const HEAD_CANCEL_CAUSE: &str = "aft_worker_escape_head_cancel_cause";
const REQUEST_RETRY_DELAYS: [Duration; 2] =
    [Duration::from_millis(250), Duration::from_millis(500)];
/// Prefrontal checks these before it stores a request, or doesn't serve the
/// request at all, so a send refused with one of them never reached the head.
/// Every other code can also mean a storage failure or a module that is
/// reloading, and says nothing about who holds the request.
const NOT_TAKEN: [&str; 4] = [
    "not_permitted",
    "invalid_params",
    "unknown_method",
    "unknown_operation",
];
/// Prefrontal holds one wait for at most this long.
const WAIT_SLICE: Duration = Duration::from_secs(100);

pub(in crate::subc) const HEAD_RAN: &str = "head_ran";
pub(in crate::subc) const HEAD_DECLINED: &str = "head_declined";
pub(in crate::subc) const HEAD_PENDING: &str = "sandbox_escape_head_pending";

const RAN_LINE: &str = "Your Fonso ran this command in its own shell. Below is your Fonso's reply, not the command's own output:";
const DECLINED_LINE: &str = "Your Fonso declined to run this command. The command did not run.";
const STILL_WITH_HEAD: &str = "Your Fonso still has this request and may still run the command. Ask again later to get its answer.";

/// The worker session's scoped route to Prefrontal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadRoute {
    pub scope: ScopeSelector,
    pub session: String,
}

#[derive(Debug)]
pub enum WireFailure {
    Refused(String),
    Unavailable,
}

pub type HeadReply = Pin<Box<dyn Future<Output = Result<Value, WireFailure>> + Send>>;

/// One request to Prefrontal. Module refusals are separate from transport
/// failures and cannot be mistaken for successful reply bodies.
pub trait HeadWire: Send + Sync {
    fn call(&self, route: HeadRoute, body: Value, timeout: Duration) -> HeadReply;
}

static LISTED: AtomicBool = AtomicBool::new(false);
static CONNECTION: StdMutex<Option<PathBuf>> = StdMutex::new(None);
#[cfg(any(test, feature = "test-hooks"))]
static TEST_WIRE: StdMutex<Option<Arc<dyn HeadWire>>> = StdMutex::new(None);

pub(in crate::subc) fn install(connection: PathBuf) {
    *CONNECTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(connection);
}

/// Replace the production wire in tests. Callers hold `CONSENT_TEST_LOCK`.
#[cfg(feature = "test-hooks")]
pub fn install_test_wire(wire: Option<Arc<dyn HeadWire>>) {
    *TEST_WIRE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = wire;
}

/// Follow the catalog: Prefrontal serves the worker escape requests only while
/// its entry lists the capability. A lost watch or an entry restarting without
/// its declarations keeps the last answer. This gates new requests only.
pub fn observe_catalog(modules: Option<&[CatalogEntry]>) {
    let Some(modules) = modules else {
        return;
    };
    let listed = match modules.iter().find(|entry| entry.module_id == ORCHESTRATOR) {
        None => false,
        Some(entry) => {
            match aft_base::protocol::catalog_presence::capability_claim(entry, CAPABILITY) {
                Some(claimed) => claimed && aft_base::protocol::catalog_presence::is_present(entry),
                None => return,
            }
        }
    };
    LISTED.store(listed, Ordering::SeqCst);
}

fn wire() -> Option<Arc<dyn HeadWire>> {
    #[cfg(any(test, feature = "test-hooks"))]
    if let Some(wire) = TEST_WIRE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
    {
        return Some(wire);
    }
    let connection = CONNECTION
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()?;
    Some(Arc::new(DaemonWire { connection }))
}

struct DaemonWire {
    connection: PathBuf,
}

impl HeadWire for DaemonWire {
    fn call(&self, route: HeadRoute, body: Value, timeout: Duration) -> HeadReply {
        let connection = self.connection.clone();
        Box::pin(async move { daemon_call(&connection, route, body, timeout).await })
    }
}

async fn daemon_call(
    connection: &Path,
    route: HeadRoute,
    body: Value,
    timeout: Duration,
) -> Result<Value, WireFailure> {
    use subc_client_rs::{CallError, CallOptions, ConsumerOptions};
    if !crate::subc::registration::module_consumer_allowed() {
        return Err(WireFailure::Unavailable);
    }
    let consumer = crate::subc::registration::connect_consumer(
        "worker_escape_route",
        connection,
        ConsumerOptions::default(),
    )
    .await
    .map_err(|_| WireFailure::Unavailable)?;
    let options = || CallOptions {
        timeout,
        route_retry_deadline: UNARY_TIMEOUT,
        ..CallOptions::default()
    };
    let opened = consumer
        .open_route_scoped(
            subc_protocol::RouteTarget::ManagementSurface {
                module_id: ORCHESTRATOR.into(),
            },
            subc_protocol::BindIdentity::new("aft-worker-escape", route.session),
            route.scope,
            options(),
        )
        .await;
    let reply = match opened {
        Ok(handle) => {
            let bytes = serde_json::to_vec(&body).expect("worker escape body is JSON");
            let reply = consumer.request(&handle, bytes, options()).await;
            let _ = consumer.close_handle(&handle, Default::default()).await;
            match reply {
                Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| WireFailure::Unavailable),
                Err(CallError::Module(body)) => Err(WireFailure::Refused(body.code)),
                Err(_) => Err(WireFailure::Unavailable),
            }
        }
        Err(_) => Err(WireFailure::Unavailable),
    };
    let _ = consumer.close().await;
    reply
}

fn envelope(method: &str, params: Value) -> Value {
    json!({"method": method, "params": params})
}

/// Prefrontal's identifier, not the AFT call key sent to `worker.escape_request`.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(transparent)]
struct RequestId(String);

/// What the head has said so far.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Answer {
    Pending(RequestId),
    Ran(String),
    Declined(Option<String>),
    Forward,
    Tombstoned,
}

fn final_answer(reply: &Value) -> Option<Answer> {
    let fields = reply.as_object()?;
    let text = |key: &str| fields.get(key).and_then(Value::as_str);
    match text("decision")? {
        "ran" if fields.len() == 2 => Some(Answer::Ran(text("output")?.to_owned())),
        "declined"
            if fields
                .keys()
                .all(|key| matches!(key.as_str(), "decision" | "note")) =>
        {
            let note = fields
                .get("note")
                .map_or(Some(None), |note| note.as_str().map(Some))?
                .map(str::trim)
                .filter(|note| !note.is_empty())
                .map(str::to_owned);
            Some(Answer::Declined(note))
        }
        "forward" if fields.len() == 1 => Some(Answer::Forward),
        _ => None,
    }
}

/// Distinguish an explicit forward from a reply that says nothing about who
/// owns the request. A wait's pending reply uses the existing request id.
fn decode(reply: &Value, waiting: Option<&RequestId>) -> Option<Answer> {
    if reply.get("decision").is_some() {
        return final_answer(reply);
    }
    if reply["state"] != "pending" {
        return None;
    }
    let id = match waiting {
        Some(id) => id.clone(),
        None => RequestId(reply["request_id"].as_str()?.to_owned()),
    };
    (!id.0.is_empty()).then_some(Answer::Pending(id))
}

#[derive(Clone, Copy)]
pub(in crate::subc) enum RequestOrigin {
    New,
    Retry { cancelled_on_timeout: bool },
}

fn decode_request(reply: Result<Value, WireFailure>) -> Option<Answer> {
    match reply {
        Ok(body) => decode(&body, None),
        Err(WireFailure::Refused(code)) if code == "request_withdrawn" => Some(Answer::Tombstoned),
        Err(WireFailure::Refused(code)) if NOT_TAKEN.contains(&code.as_str()) => {
            Some(Answer::Forward)
        }
        Err(_) => None,
    }
}

fn decode_wait(reply: Result<Value, WireFailure>, id: &RequestId) -> Option<Answer> {
    decode(&reply.ok()?, Some(id))
}

pub(in crate::subc) fn owns(request: &Value) -> bool {
    request.get(HEAD_OWNER).is_some()
}

pub(super) fn mark_owned(request: &mut Value) {
    request[HEAD_OWNER] = json!(true);
}

pub(super) fn retry_origin(request: &Value) -> Option<RequestOrigin> {
    owns(request).then(|| RequestOrigin::Retry {
        cancelled_on_timeout: request[HEAD_CANCEL_CAUSE] == CancelCause::Expired.as_str(),
    })
}

/// The head is asked only when the user chose it and the head's level for this
/// project is looser than the worker's (off < credentials < standard < strict).
pub(super) fn eligible(identity: &RouteIdentity, ctx: &AppContext, grant: &Permission) -> bool {
    let Permission::SandboxEscape { escapes_level, .. } = grant else {
        return false;
    };
    if !access_grants::alfonso_worker(identity) || !LISTED.load(Ordering::SeqCst) {
        return false;
    }
    let settings = ctx.config_unpinned();
    let head = crate::sandbox_spawn::effective_profile_mode(
        &settings.sandbox,
        false,
        ctx.is_daemon_mode(),
    );
    settings.sandbox.worker_escape_route == SandboxWorkerEscapeRoute::Head
        && serde_json::from_value::<SandboxMode>(json!(escapes_level))
            .is_ok_and(|worker| head < worker)
}

fn request_params(call: &HeldCall, prep: &Prepared) -> Value {
    let Permission::SandboxEscape {
        command,
        cwd,
        shell,
        reason,
        ..
    } = &prep.grant
    else {
        unreachable!("only a sandbox escape has a head request");
    };
    let powershell = call.tool == "powershell"
        || shell
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| matches!(stem, "pwsh" | "powershell"));
    json!({
        "request_key": prep.call_key,
        "command": command,
        "folder": path_field(cwd),
        "reason": reason,
        "shell": if powershell { "powershell" } else { "bash" },
    })
}

async fn request_head(
    wire: &dyn HeadWire,
    route: &HeadRoute,
    call: &HeldCall,
    prep: &Prepared,
    deadline: Instant,
    route_hold: &RouteHold,
) -> Result<Answer, Hold> {
    let request = envelope(REQUEST, request_params(call, prep));
    let mut delays = REQUEST_RETRY_DELAYS.into_iter();
    let first_request = matches!(prep.head_request, Some(RequestOrigin::New));
    let mut sent = false;
    let mut refused = false;
    loop {
        let stopping = stop(call, route_hold, deadline);
        let stopping = if stopping.is_none() && sent {
            let Some(delay) = delays.next() else {
                if first_request && refused {
                    // An error that outlasts the retries may be permanent, and
                    // then no later call could ever move this request on.
                    return take_back(wire, route, call, prep).await;
                }
                return Err(still_pending(call));
            };
            tokio::time::sleep(delay.min(deadline.saturating_duration_since(Instant::now()))).await;
            stop(call, route_hold, deadline)
        } else {
            stopping
        };
        if let Some((cause, hold)) = stopping {
            if !sent && first_request {
                discard(call, prep).await;
            } else if let Some(cause) = cause {
                // The head may own the request even though we have no id.
                remember_cancel_cause(call, prep, cause).await;
                match cancel(wire, route, CancelTarget::Key(&prep.call_key)).await {
                    Cancel::Cancelled | Cancel::Answered(Answer::Forward) => {
                        // A forward cannot file a card once the call has stopped.
                        discard(call, prep).await;
                    }
                    Cancel::Answered(answer @ (Answer::Ran(_) | Answer::Declined(_))) => {
                        return Ok(answer);
                    }
                    _ => {}
                }
            }
            return Err(hold);
        }
        // A lost reply can follow an accepted request. Resend the same key on
        // the same worker route to recover the request id or final answer.
        let reply = wire
            .call(route.clone(), request.clone(), UNARY_TIMEOUT)
            .await;
        refused = matches!(reply, Err(WireFailure::Refused(_)));
        match decode_request(reply) {
            // The refusal speaks only for this send. Prefrontal checks the
            // route before it looks up the key, so the head can still hold the
            // request from an earlier send.
            Some(Answer::Forward) if refused && (sent || !first_request) => {
                return take_back(wire, route, call, prep).await;
            }
            Some(answer) => return Ok(answer),
            None => {}
        }
        sent = true;
    }
}

/// Cancel the request by its key so the person can be asked instead. Without a
/// confirmed cancellation the head may still act on it, so it stays there.
async fn take_back(
    wire: &dyn HeadWire,
    route: &HeadRoute,
    call: &HeldCall,
    prep: &Prepared,
) -> Result<Answer, Hold> {
    match cancel(wire, route, CancelTarget::Key(&prep.call_key)).await {
        Cancel::Cancelled => Ok(Answer::Forward),
        Cancel::Answered(answer) => Ok(answer),
        Cancel::Unconfirmed => Err(still_pending(call)),
    }
}

/// Ask the head first. `None` means file the person's card as usual.
pub(in crate::subc) async fn ask(
    call: &HeldCall,
    prep: &mut Prepared,
    deadline: Instant,
    route_hold: &RouteHold,
) -> Option<Hold> {
    let origin = prep.head_request?;
    let Some(wire) = wire() else {
        return match origin {
            RequestOrigin::New => forward(call, prep).await,
            RequestOrigin::Retry { .. } => Some(still_pending(call)),
        };
    };
    let route = HeadRoute {
        scope: prep.selector.clone(),
        session: call.identity.session.clone(),
    };
    let mut answer = match request_head(&*wire, &route, call, prep, deadline, route_hold).await {
        Ok(answer) => answer,
        Err(hold) => return Some(hold),
    };
    loop {
        let id = match answer {
            Answer::Pending(id) => id,
            Answer::Forward => {
                if let Some(hold) = forward(call, prep).await {
                    return Some(hold);
                }
                // The call can stop or run out of time while Prefrontal
                // cancels or forwards the request, and nobody would be left to
                // use the person's answer. After a lost connection the ask
                // stays saved, and the retried call files its card.
                let (cause, hold) = stop(call, route_hold, deadline)?;
                if cause.is_some() {
                    discard(call, prep).await;
                }
                return Some(hold);
            }
            Answer::Tombstoned => {
                discard(call, prep).await;
                let response = match origin {
                    RequestOrigin::Retry {
                        cancelled_on_timeout: true,
                    } => expired_answer(call),
                    _ => refused_answer(call, "access_withdrawn"),
                };
                return Some(Hold::Answer(response));
            }
            Answer::Ran(output) => {
                let text = format!("{RAN_LINE}\n\n{output}");
                let response = Response::success(
                    &call.request_id,
                    json!({"sandbox_escape": HEAD_RAN, "head_reply": output}),
                );
                return Some(settle(call, prep, HEAD_RAN, response, text).await);
            }
            Answer::Declined(note) => {
                let text = match note {
                    Some(note) => format!("{DECLINED_LINE} Your Fonso's note: {note}"),
                    None => DECLINED_LINE.to_owned(),
                };
                let response = Response::error(
                    &call.request_id,
                    aft_engine::sandbox_spawn::sandbox_escape::DECLINED_CODE,
                    text.as_str(),
                );
                return Some(settle(call, prep, HEAD_DECLINED, response, text).await);
            }
        };
        if let Some((cause, hold)) = stop(call, route_hold, deadline) {
            if cause.is_some() {
                cancel_stopped_call(call, prep, &*wire, &route, &id).await;
            }
            return Some(hold);
        }
        let mut budget = deadline
            .saturating_duration_since(Instant::now())
            .min(WAIT_SLICE);
        if let Some(run) = run_permission_budget(call) {
            budget = budget.min(run.remaining());
        }
        let waiting = wire.call(
            route.clone(),
            envelope(
                WAIT,
                json!({"request_id": id, "budget_ms": budget.as_millis() as u64}),
            ),
            budget + UNARY_TIMEOUT,
        );
        tokio::pin!(waiting);
        let reply = loop {
            tokio::select! {
                reply = &mut waiting => break reply,
                _ = tokio::time::sleep(SIGNAL_POLL) => {
                    if let Some((cause, hold)) = stop(call, route_hold, deadline) {
                        if cause.is_some() {
                            cancel_stopped_call(call, prep, &*wire, &route, &id).await;
                        }
                        return Some(hold);
                    }
                }
            }
        };
        answer = match decode_wait(reply, &id) {
            Some(answer) => answer,
            // Until the head has answered or cancellation is confirmed,
            // filing a card could let the worker and head run the same command.
            None => match cancel(&*wire, &route, CancelTarget::Id(&id)).await {
                Cancel::Cancelled => Answer::Forward,
                Cancel::Answered(answer) => answer,
                Cancel::Unconfirmed => return Some(still_pending(call)),
            },
        };
    }
}

async fn forward(call: &HeldCall, prep: &mut Prepared) -> Option<Hold> {
    // No card has been filed yet, and the head may have taken minutes to answer.
    let everyday = match card_transport() {
        Some(transport) => transport.owns_card_check_setting(UNARY_TIMEOUT).await,
        None => false,
    };
    presence::mark_everyday(&mut prep.request, everyday);
    let key = prep.key.clone();
    let call_key = prep.call_key.clone();
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut request = stored_request(&prep.request, Some(&call.identity));
    #[cfg(unix)]
    program_offer::retain_project_id(
        &mut request,
        call.executor.actor_context(&call.identity.root).as_deref(),
        &prep.grant,
    );
    match with_db(call, move |conn, _| {
        asks::replace_request(conn, &key, &call_key, &request)
    })
    .await
    {
        Ok(true) => None,
        _ => Some(Hold::Answer(unavailable_answer(call))),
    }
}

fn still_pending(call: &HeldCall) -> Hold {
    Hold::Shared((
        Response::error(&call.request_id, HEAD_PENDING, STILL_WITH_HEAD),
        Some(STILL_WITH_HEAD.into()),
    ))
}

#[derive(Clone, Copy)]
enum CancelCause {
    Expired,
    Withdrawn,
}

impl CancelCause {
    fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::Withdrawn => "withdrawn",
        }
    }
}

/// A stopped call keeps its reply even if the head confirms cancellation.
/// Dropping the connection stops waiting without cancelling the request.
fn stop(
    call: &HeldCall,
    route_hold: &RouteHold,
    deadline: Instant,
) -> Option<(Option<CancelCause>, Hold)> {
    match stop_signal(call, route_hold) {
        Some(Stop::Detach) => return Some((None, Hold::Abandoned)),
        Some(Stop::Withdraw) => return Some((Some(CancelCause::Withdrawn), Hold::Abandoned)),
        Some(Stop::RunEnded) => {
            return Some((
                Some(CancelCause::Withdrawn),
                Hold::Answer(refused_answer(call, "access_withdrawn")),
            ));
        }
        None => {}
    }
    if run_permission_budget(call).is_some_and(|budget| budget.remaining().is_zero()) {
        return Some((
            Some(CancelCause::Expired),
            Hold::Answer(refused_answer(call, ACCESS_TIMEOUT)),
        ));
    }
    (Instant::now() >= deadline).then(|| {
        (
            Some(CancelCause::Expired),
            Hold::Answer(expired_answer(call)),
        )
    })
}

/// A cancel reply can be lost too. Keep the first cause with the ask because
/// the head's refusal on retry does not distinguish an expiry from a withdrawal.
async fn remember_cancel_cause(call: &HeldCall, prep: &Prepared, cause: CancelCause) {
    let key = prep.key.clone();
    let call_key = prep.call_key.clone();
    if let Err(error) = with_db(call, move |conn, _| {
        if let Some(mut request) = asks::get(conn, &key)?
            .filter(|row| row.call_key.as_deref() == Some(call_key.as_str()))
            .and_then(|row| row.request)
            .filter(|request| owns(request) && request.get(HEAD_CANCEL_CAUSE).is_none())
        {
            request[HEAD_CANCEL_CAUSE] = json!(cause.as_str());
            asks::replace_request(conn, &key, &call_key, &request)?;
        }
        Ok(())
    })
    .await
    {
        log::warn!("sandbox escape head cancellation cause was not saved: {error}");
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Cancel {
    Cancelled,
    Answered(Answer),
    Unconfirmed,
}

fn decode_cancel(reply: Result<Value, WireFailure>) -> Cancel {
    let Ok(mut reply) = reply else {
        return Cancel::Unconfirmed;
    };
    let Some(fields) = reply.as_object_mut() else {
        return Cancel::Unconfirmed;
    };
    match fields.remove("cancelled") {
        Some(Value::Bool(true)) if fields.is_empty() => Cancel::Cancelled,
        Some(Value::Bool(false)) => {
            final_answer(&reply).map_or(Cancel::Unconfirmed, Cancel::Answered)
        }
        _ => Cancel::Unconfirmed,
    }
}

enum CancelTarget<'a> {
    Id(&'a RequestId),
    Key(&'a str),
}

async fn cancel(wire: &dyn HeadWire, route: &HeadRoute, target: CancelTarget<'_>) -> Cancel {
    let (params, identifier) = match target {
        CancelTarget::Id(id) => (json!({"request_id": id}), id.0.as_str()),
        CancelTarget::Key(key) => (json!({"request_key": key}), key),
    };
    let body = envelope(CANCEL, params);
    let result = decode_cancel(wire.call(route.clone(), body, UNARY_TIMEOUT).await);
    if matches!(result, Cancel::Unconfirmed) {
        log::warn!("worker sandbox escape cancel was not accepted: request={identifier}");
    }
    result
}

async fn cancel_stopped_call(
    call: &HeldCall,
    prep: &Prepared,
    wire: &dyn HeadWire,
    route: &HeadRoute,
    id: &RequestId,
) {
    // A stopped call cannot file a card or deliver the head's reply. If it
    // may still have a head reply, keep its key for a retry.
    if matches!(
        cancel(wire, route, CancelTarget::Id(id)).await,
        Cancel::Cancelled
    ) {
        discard(call, prep).await;
    }
}

/// Record the head's answer and retire the unfiled ask, so the same command
/// asked again later starts a new request.
async fn settle(
    call: &HeldCall,
    prep: &Prepared,
    decision: &'static str,
    response: Response,
    text: String,
) -> Hold {
    let call_key = prep.call_key.clone();
    if let Err(error) = with_db(call, move |conn, _| {
        records::note_decision(conn, &call_key, decision)
    })
    .await
    {
        log::warn!("sandbox escape head decision record failed: {error}");
    }
    discard(call, prep).await;
    // The reply text is the head's, not a formatted command result.
    Hold::Shared((response, Some(text)))
}

pub(in crate::subc) fn is_head_decision(decision: &str) -> bool {
    matches!(decision, HEAD_RAN | HEAD_DECLINED)
}

#[cfg(test)]
#[path = "head_route/contract_tests.rs"]
mod contract_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_decode_without_treating_unknown_replies_as_explicit_forwards() {
        let id = RequestId("esc_1".into());
        assert_eq!(
            decode(&json!({"request_id": "esc_1", "state": "pending"}), None),
            Some(Answer::Pending(id.clone()))
        );
        assert_eq!(
            decode(&json!({"state": "pending"}), Some(&id)),
            Some(Answer::Pending(id.clone()))
        );
        assert_eq!(
            decode(&json!({"decision": "ran", "output": "seen"}), Some(&id)),
            Some(Answer::Ran("seen".into()))
        );
        assert_eq!(
            decode(&json!({"decision": "declined", "note": "  "}), None),
            Some(Answer::Declined(None))
        );
        assert_eq!(
            decode(&json!({"decision": "declined", "note": "not now"}), None),
            Some(Answer::Declined(Some("not now".into())))
        );
        assert_eq!(
            decode(&json!({"decision": "forward"}), None),
            Some(Answer::Forward)
        );
        for reply in [
            json!({"decision": "approved"}),
            json!({"decision": "ran"}),
            json!({"decision": "declined", "note": 42}),
            json!({"state": "pending"}),
            json!({"code": "unknown_operation"}),
            json!(null),
        ] {
            assert_eq!(decode(&reply, None), None, "{reply}");
        }
    }

    #[test]
    fn only_refusals_that_stored_nothing_forward() {
        for code in [
            "not_permitted",
            "invalid_params",
            "unknown_method",
            "unknown_operation",
        ] {
            assert_eq!(
                decode_request(Err(WireFailure::Refused(code.into()))),
                Some(Answer::Forward)
            );
        }
        for reply in [
            Err(WireFailure::Unavailable),
            Err(WireFailure::Refused(String::new())),
            Err(WireFailure::Refused("internal_error".into())),
            Err(WireFailure::Refused("module_reloading".into())),
            Ok(json!({"code": "not_permitted"})),
            Ok(json!({"decision": "forward", "extra": true})),
        ] {
            assert_eq!(decode_request(reply), None);
        }
    }

    #[test]
    fn the_capability_follows_prefrontals_catalog_entry() {
        let entry = |id: &str, provides: Option<Vec<&str>>| -> CatalogEntry {
            let mut entry = json!({"module_id": id, "roles": [], "control_ops": []});
            if let Some(provides) = provides {
                entry["capabilities"] =
                    json!({"provides": provides, "requires": [], "must_never_reach": []});
            }
            serde_json::from_value(entry).unwrap()
        };
        let listed = || LISTED.load(Ordering::SeqCst);
        observe_catalog(Some(&[entry(ORCHESTRATOR, Some(vec![CAPABILITY]))]));
        assert!(listed());
        // A lost watch or a restarting entry without declarations keeps the answer.
        observe_catalog(None);
        observe_catalog(Some(&[entry(ORCHESTRATOR, None)]));
        assert!(listed());
        observe_catalog(Some(&[entry(ORCHESTRATOR, Some(vec![]))]));
        assert!(!listed());
        observe_catalog(Some(&[entry(ORCHESTRATOR, Some(vec![CAPABILITY]))]));
        observe_catalog(Some(&[entry("other", Some(vec![CAPABILITY]))]));
        assert!(!listed());
    }
}

//! Let a worker's head answer its sandbox escape request before the person.
//!
//! With `sandbox.worker_escape_route` set to `head`, and only while the head's
//! sandbox level is looser than the worker's, AFT hands a worker's escape
//! request to Prefrontal before filing the person's card. The head can run the
//! command itself and send back what it saw, decline, or forward the request.
//! The head can never approve an escape: AFT does not run the worker's command
//! for it. A forward, a refusal, an unknown reply, a missing capability or an
//! unreachable Prefrontal all lead to the ordinary card, filed unchanged.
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
/// Prefrontal holds one wait for at most this long.
const WAIT_SLICE: Duration = Duration::from_secs(100);

pub(in crate::subc) const HEAD_RAN: &str = "head_ran";
pub(in crate::subc) const HEAD_DECLINED: &str = "head_declined";

const RAN_LINE: &str = "Your Fonso ran this command outside the sandbox. Below is the Fonso's reply, not the command's own output:";
const DECLINED_LINE: &str =
    "Your Fonso declined to run this command outside the sandbox. The command did not run.";

/// The worker session's scoped route to Prefrontal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeadRoute {
    pub scope: ScopeSelector,
    pub session: String,
}

pub type HeadReply = Pin<Box<dyn Future<Output = Option<Value>> + Send>>;

/// One request to Prefrontal. `None` stands for every failure: a refusal, an
/// unknown operation, a transport error or a reply that is not JSON.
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
#[cfg(any(test, feature = "test-hooks"))]
pub fn install_test_wire(wire: Option<Arc<dyn HeadWire>>) {
    *TEST_WIRE
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = wire;
}

/// Follow the catalog: Prefrontal serves the worker escape requests only while
/// its entry lists the capability. A lost watch or an entry restarting without
/// its declarations keeps the last answer; a call that then fails still falls
/// back to the card.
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
) -> Option<Value> {
    use subc_client_rs::{CallOptions, ConsumerOptions};
    if !crate::subc::registration::module_consumer_allowed() {
        return None;
    }
    let consumer = crate::subc::registration::connect_consumer(
        "worker_escape_route",
        connection,
        ConsumerOptions::default(),
    )
    .await
    .ok()?;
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
            reply.ok()
        }
        Err(_) => None,
    };
    let _ = consumer.close().await;
    serde_json::from_slice(&reply?).ok()
}

fn envelope(method: &str, params: Value) -> Value {
    json!({"method": method, "params": params})
}

/// What the head has said so far.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Pending(String),
    Ran(String),
    Declined(Option<String>),
    Forward,
}

/// Read a request or wait reply. A wait's pending reply names no request id;
/// `waiting` supplies the one being waited on.
pub fn decode(reply: &Value, waiting: Option<&str>) -> Answer {
    let text = |key: &str| reply.get(key).and_then(Value::as_str);
    match text("decision") {
        Some("ran") => Answer::Ran(text("output").unwrap_or_default().to_owned()),
        Some("declined") => Answer::Declined(
            text("note")
                .map(str::trim)
                .filter(|note| !note.is_empty())
                .map(str::to_owned),
        ),
        Some(_) => Answer::Forward,
        None if text("state") == Some("pending") => text("request_id")
            .or(waiting)
            .filter(|id| !id.is_empty())
            .map_or(Answer::Forward, |id| Answer::Pending(id.to_owned())),
        None => Answer::Forward,
    }
}

/// The head is asked only when the user chose it and the head's level for this
/// project is looser than the worker's (off < credentials < standard < strict).
fn eligible(call: &HeldCall, prep: &Prepared) -> Option<(Arc<dyn HeadWire>, Value)> {
    let Permission::SandboxEscape {
        command,
        cwd,
        shell,
        escapes_level,
        reason,
        ..
    } = &prep.grant
    else {
        return None;
    };
    if !access_grants::alfonso_worker(&call.identity) || !LISTED.load(Ordering::SeqCst) {
        return None;
    }
    let ctx = call.executor.actor_context(&call.identity.root)?;
    let settings = ctx.config_unpinned();
    let worker: SandboxMode = serde_json::from_value(json!(escapes_level)).ok()?;
    let head = crate::sandbox_spawn::effective_profile_mode(&settings.sandbox, false);
    if settings.sandbox.worker_escape_route != SandboxWorkerEscapeRoute::Head || head >= worker {
        return None;
    }
    let powershell = call.tool == "powershell"
        || shell
            .file_stem()
            .and_then(|stem| stem.to_str())
            .is_some_and(|stem| matches!(stem, "pwsh" | "powershell"));
    let params = json!({
        "request_key": prep.call_key,
        "command": command,
        "folder": cwd.to_string_lossy(),
        "reason": reason,
        "shell": if powershell { "powershell" } else { "bash" },
    });
    Some((wire()?, params))
}

/// Ask the head first. `None` means file the person's card as usual.
pub(in crate::subc) async fn ask(
    call: &HeldCall,
    prep: &Prepared,
    deadline: Instant,
    route_hold: &RouteHold,
) -> Option<Hold> {
    let (wire, params) = eligible(call, prep)?;
    let route = HeadRoute {
        scope: prep.selector.clone(),
        session: call.identity.session.clone(),
    };
    let mut answer = wire
        .call(route.clone(), envelope(REQUEST, params), UNARY_TIMEOUT)
        .await
        .map_or(Answer::Forward, |reply| decode(&reply, None));
    loop {
        let id = match answer {
            Answer::Pending(id) => id,
            Answer::Forward => return None,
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
                    Some(note) => format!("{DECLINED_LINE} The Fonso's note: {note}"),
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
        if let Some((cancels, hold)) = stop(call, route_hold, deadline) {
            if cancels {
                cancel(&*wire, &route, &id).await;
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
                    if let Some((cancels, hold)) = stop(call, route_hold, deadline) {
                        if cancels {
                            cancel(&*wire, &route, &id).await;
                        }
                        return Some(hold);
                    }
                }
            }
        };
        answer = match reply {
            Some(reply) => decode(&reply, Some(&id)),
            None => {
                // The head may still hold the request; take it back before
                // the person is asked, so the command can't run twice.
                cancel(&*wire, &route, &id).await;
                Answer::Forward
            }
        };
    }
}

/// Whether to stop waiting, whether to take the request back from the head,
/// and how the call ends. A dropped connection or a module restart keeps the
/// request: the retried call finds it again by its request key.
fn stop(call: &HeldCall, route_hold: &RouteHold, deadline: Instant) -> Option<(bool, Hold)> {
    match stop_signal(call, route_hold) {
        Some(Stop::Detach) => return Some((false, Hold::Abandoned)),
        Some(Stop::Withdraw) => return Some((true, Hold::Abandoned)),
        Some(Stop::RunEnded) => {
            return Some((true, Hold::Answer(refused_answer(call, "access_withdrawn"))));
        }
        None => {}
    }
    if run_permission_budget(call).is_some_and(|budget| budget.remaining().is_zero()) {
        return Some((true, Hold::Answer(refused_answer(call, ACCESS_TIMEOUT))));
    }
    (Instant::now() >= deadline).then(|| (true, Hold::Answer(expired_answer(call))))
}

async fn cancel(wire: &dyn HeadWire, route: &HeadRoute, id: &str) {
    let body = envelope(CANCEL, json!({"request_id": id}));
    if wire
        .call(route.clone(), body, UNARY_TIMEOUT)
        .await
        .is_none()
    {
        log::warn!("worker sandbox escape cancel was not accepted: request={id}");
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
mod tests {
    use super::*;

    #[test]
    fn replies_decode_to_the_heads_answer_and_anything_else_forwards() {
        assert_eq!(
            decode(&json!({"request_id": "wer_1", "state": "pending"}), None),
            Answer::Pending("wer_1".into())
        );
        assert_eq!(
            decode(&json!({"state": "pending"}), Some("wer_1")),
            Answer::Pending("wer_1".into())
        );
        assert_eq!(
            decode(&json!({"decision": "ran", "output": "seen"}), Some("wer_1")),
            Answer::Ran("seen".into())
        );
        assert_eq!(
            decode(&json!({"decision": "declined", "note": "  "}), None),
            Answer::Declined(None)
        );
        assert_eq!(
            decode(&json!({"decision": "declined", "note": "not now"}), None),
            Answer::Declined(Some("not now".into()))
        );
        for reply in [
            json!({"decision": "forward"}),
            json!({"decision": "approved"}),
            json!({"state": "pending"}),
            json!({"code": "unknown_operation"}),
            json!(null),
        ] {
            assert_eq!(decode(&reply, None), Answer::Forward, "{reply}");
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

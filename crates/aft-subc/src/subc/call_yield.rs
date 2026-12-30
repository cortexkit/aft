//! Handing back a waiting call: the tool-provider contract's `call-yield/v1`.
//!
//! A session runner sends `tool.yield` when a person's message or an urgent
//! notice is ready for the agent while a tool call is still waiting. AFT hands
//! back two kinds of call, and never cancels the work either one waits for:
//!
//! - a `bash` call waiting for its command in the foreground: its command
//!   becomes an ordinary background task, the call answers at once with the
//!   task id, and the task's completion later reaches the launching session as
//!   a notice, like any background task's;
//! - a `bash_watch` call: the watch ends with what it has seen so far, as when
//!   its own time limit passes, and the task is left untouched.
//!
//! A runner restart instead retains a running held reply and delivers the
//! command or watch's terminal result through the call ledger, without a notice.
//!
//! Every other call answers `not_yieldable`. The contract is §4.6 of
//! `CONTRACT.md` in `cortexkit-role-tool-provider`; its strings, request
//! parsing and answer shapes come from that crate.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use cortexkit_role_tool_provider::call_yield::YieldAnswer as WireAnswer;
use cortexkit_role_tool_provider::errors;
use cortexkit_role_tool_provider::stop_session::SessionKey;
use serde_json::Value;
use subc_protocol::ErrorBody;

use super::RouteChannel;
use crate::db::call_ledger as ledger;

/// The provider capability (manifest and `role.describe`) promising
/// `tool.yield`, and the route-bind capability a consumer declares to opt in.
pub(crate) use cortexkit_role_tool_provider::CALL_YIELD_V1 as CALL_YIELD;

/// The catalog tag on each tool whose waiting calls can be handed back.
pub(crate) use cortexkit_role_tool_provider::CALL_YIELD_TOOL_TAG;

/// The role operation asking a waiting call to hand back.
pub(crate) use cortexkit_role_tool_provider::ops::TOOL_YIELD;

/// These reasons use the ordinary background handoff, not a held reply.
pub(crate) use cortexkit_role_tool_provider::call_yield::{PERSON_MESSAGE, URGENT_NOTICE};

pub(super) const RUNNER_RESTART: &str = "runner_restart";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum YieldReason {
    PersonMessage,
    UrgentNotice,
    RunnerRestart,
    Unsupported,
}

impl YieldReason {
    pub(super) fn of(reason: &str) -> Self {
        match reason {
            PERSON_MESSAGE => Self::PersonMessage,
            URGENT_NOTICE => Self::UrgentNotice,
            RUNNER_RESTART => Self::RunnerRestart,
            _ => Self::Unsupported,
        }
    }

    pub(super) fn is_handoff(self) -> bool {
        matches!(self, Self::PersonMessage | Self::UrgentNotice)
    }

    pub(super) fn setting_refusal(self, identity: &super::RouteIdentity) -> Option<NotYieldable> {
        (self == Self::PersonMessage
            && super::personal_permissions::marked(identity.scope.as_ref())
            && !identity.detach_on_user_message())
        .then_some(NotYieldable::SettingOff)
    }
}

/// Whether a route's consumer opted in to call yielding. The contract asks
/// for all three of `tool-result/v1`, `held-reply/v1` and `call-yield/v1`.
pub(crate) use cortexkit_role_tool_provider::consumer_reads_call_yield_v1 as consumer_reads_call_yield;

/// The tools whose waiting calls AFT can hand back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum YieldableTool {
    Bash,
    BashWatch,
}

impl YieldableTool {
    pub(super) fn of(name: &str) -> Option<Self> {
        match name {
            "bash" => Some(Self::Bash),
            "bash_watch" => Some(Self::BashWatch),
            _ => None,
        }
    }
}

/// A decoded `tool.yield` request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct YieldRequest {
    pub(super) call_key: String,
    pub(super) reason: String,
}

/// Decode `{name: "tool.yield", arguments: {call_key, reason}}` with the
/// role crate's checks. A malformed request is refused as `invalid_request`
/// naming the field.
pub(super) fn parse_request(body: &Value) -> Result<YieldRequest, ErrorBody> {
    let request: cortexkit_role_tool_provider::call::ToolCallRequest =
        serde_json::from_value(body.clone())
            .map_err(|error| errors::invalid_request("arguments", error.to_string()))?;
    let arguments = cortexkit_role_tool_provider::call_yield::parse_yield_request(&request)?;
    Ok(YieldRequest {
        call_key: arguments.call_key,
        reason: arguments.reason,
    })
}

/// Why an open call cannot hand back now. Each is sent as the
/// `not_yieldable` answer's `reason`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NotYieldable {
    /// The route's consumer did not declare `call-yield/v1` (with
    /// `tool-result/v1` and `held-reply/v1`) when it opened the route.
    NotNegotiated,
    /// The call is not a `bash` or `bash_watch` call.
    Tool,
    /// The call is not waiting: a `bash` call still starting its command or
    /// already sending its result, or a watch that already ended.
    NotWaiting,
    /// The call belongs to a delegated worker or a codemode run, which keep
    /// holding their calls.
    Scope,
    /// The route never receives a task's completion notice, so a handed-back
    /// command's result would not reach the session.
    NoNotices,
    /// There is no authorized session notice path for the held task.
    NoSessionNotice,
    /// The provider does not act on this reason.
    Reason,
    /// The person's shell waits are configured to continue when a message arrives.
    SettingOff,
}

impl NotYieldable {
    fn code(self) -> &'static str {
        match self {
            Self::NotNegotiated => "not_negotiated",
            Self::Tool => "tool_not_yieldable",
            Self::NotWaiting => "not_waiting",
            Self::Scope => "scope_not_yieldable",
            Self::NoNotices => "no_completion_notices",
            Self::NoSessionNotice => "no_session_notice",
            Self::Reason => "reason_not_supported",
            Self::SettingOff => "setting_off",
        }
    }
}

/// Why no call on this route can hand back, or `None` when its calls may.
///
/// A route qualifies when its consumer opted in, it receives task completion
/// notices (so a handed-back command's result still reaches the session), and
/// it is a head agent's route. A delegated worker's or a codemode run's route
/// keeps holding its calls as before: the contract leaves scopes to the
/// provider, and those callers have no session that a notice could wake.
pub(super) fn route_refusal(identity: &super::RouteIdentity) -> Option<NotYieldable> {
    if !identity.call_yield {
        return Some(NotYieldable::NotNegotiated);
    }
    if !identity.trust.allows_bash_observation() {
        return Some(NotYieldable::NoNotices);
    }
    let head = identity.tool_scope_kind() == Some(subc_protocol::scope::ScopeKind::Head);
    if !head || identity.run_owner.is_some() || identity.run_scope.get().is_some() {
        return Some(NotYieldable::Scope);
    }
    None
}

pub(super) fn restart_route_refusal(identity: &super::RouteIdentity) -> Option<NotYieldable> {
    (!identity.call_yield).then_some(NotYieldable::NotNegotiated)
}

/// The bare answer to `tool.yield`; never a route error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum YieldAnswer {
    /// The call's final frame follows within five seconds, the contract's
    /// deadline for an accepted yield.
    Accepted,
    NotYieldable(NotYieldable),
    /// No open call under that key for this carrier on this route: never
    /// admitted, already answered, or already handed back.
    UnknownCall,
}

impl YieldAnswer {
    pub(super) fn body(self) -> Value {
        let answer = match self {
            Self::Accepted => WireAnswer::Accepted,
            Self::NotYieldable(reason) => WireAnswer::NotYieldable {
                reason: Some(reason.code().to_owned()),
            },
            Self::UnknownCall => WireAnswer::UnknownCall,
        };
        serde_json::to_value(answer).expect("yield answers are JSON")
    }
}

/// The yield signals of the `bash_watch` calls waiting right now, by request.
///
/// A pending stop keeps the signal alive until it has checked for completion.
/// Other dead entries are pruned whenever a new watch registers.
pub(super) struct WatchYields {
    state: Mutex<WatchState>,
    recovery_until: Instant,
    /// Whether a task is waiting to settle the saved watches of projects that
    /// have not come back. One is enough: every such watch was saved before
    /// this process started.
    settling_abandoned: std::sync::atomic::AtomicBool,
}

// Recovered waits were all started in a previous provider incarnation. Both
// the primary watch limit and the worker transport limit are under 35 minutes.
const MAX_RECOVERED_WATCH_LIFETIME: Duration = Duration::from_secs(35 * 60);

#[derive(Default)]
struct WatchState {
    watches: HashMap<WatchId, OwnedWatch>,
    recovery_fences: BTreeSet<SessionKey>,
}

impl Default for WatchYields {
    fn default() -> Self {
        Self {
            state: Mutex::default(),
            recovery_until: Instant::now() + MAX_RECOVERED_WATCH_LIFETIME,
            settling_abandoned: Default::default(),
        }
    }
}

#[derive(PartialEq, Eq, Hash)]
enum WatchId {
    Request(RouteChannel, u64),
    Recovered(crate::db::call_ledger::Key),
}

struct OwnedWatch {
    session: Option<SessionKey>,
    signal: Weak<crate::commands::bash_watch::YieldSignal>,
    stop_selected: bool,
}

pub(super) struct WatchStop {
    pub(super) request: Option<(RouteChannel, u64)>,
    pub(super) signal: Arc<crate::commands::bash_watch::YieldSignal>,
}

impl WatchYields {
    /// A new signal for the watch answering request `corr` on `route`.
    pub(super) fn register(
        &self,
        route: RouteChannel,
        corr: u64,
        session: Option<SessionKey>,
    ) -> Arc<crate::commands::bash_watch::YieldSignal> {
        let signal = Arc::new(crate::commands::bash_watch::YieldSignal::default());
        self.track(WatchId::Request(route, corr), session, &signal);
        signal
    }

    fn track(
        &self,
        id: WatchId,
        session: Option<SessionKey>,
        signal: &Arc<crate::commands::bash_watch::YieldSignal>,
    ) -> bool {
        let mut state = self.lock();
        if matches!(&id, WatchId::Recovered(_))
            && session
                .as_ref()
                .is_some_and(|session| state.recovery_fences.contains(session))
        {
            return false;
        }
        state
            .watches
            .retain(|_, watch| watch.signal.strong_count() > 0);
        state.watches.insert(
            id,
            OwnedWatch {
                session,
                signal: Arc::downgrade(signal),
                stop_selected: false,
            },
        );
        true
    }

    fn move_to_held(
        &self,
        route: RouteChannel,
        corr: u64,
        key: &ledger::Key,
        signal: &Arc<crate::commands::bash_watch::YieldSignal>,
    ) -> bool {
        let mut state = self.lock();
        let request = WatchId::Request(route, corr);
        let Some(watch) = state.watches.get(&request) else {
            // An earlier attempt to save this hold moved the watch, then failed.
            return state
                .watches
                .get(&WatchId::Recovered(key.clone()))
                .is_some_and(|watch| Weak::ptr_eq(&watch.signal, &Arc::downgrade(signal)));
        };
        if !Weak::ptr_eq(&watch.signal, &Arc::downgrade(signal))
            || watch.stop_selected
            || watch
                .session
                .as_ref()
                .is_some_and(|session| state.recovery_fences.contains(session))
        {
            return false;
        }
        let watch = state.watches.remove(&request).expect("watch is locked");
        state.watches.insert(WatchId::Recovered(key.clone()), watch);
        true
    }

    pub(super) fn can_fence_owner(&self, session: &SessionKey) -> bool {
        let state = self.lock();
        state.recovery_fences.len() < super::stop_session::MAX_PROVIDER_RECEIPTS
            || state.recovery_fences.contains(session)
    }

    /// Fence recovery and collect registered watches under the same lock.
    #[cfg(test)]
    pub(super) fn stop_session(&self, session: &SessionKey) -> Vec<WatchStop> {
        self.stop_session_with_registered(session).0
    }

    pub(super) fn stop_session_with_registered(
        &self,
        session: &SessionKey,
    ) -> (Vec<WatchStop>, HashSet<ledger::Key>, bool) {
        let mut state = self.lock();
        let owns_fence =
            Instant::now() < self.recovery_until && state.recovery_fences.insert(session.clone());
        let mut registered = HashSet::new();
        let stops: Vec<_> = state
            .watches
            .iter_mut()
            .filter_map(|(id, watch)| {
                if watch.session.as_ref() != Some(session) {
                    return None;
                }
                let signal = watch.signal.upgrade()?;
                // Reserve the identity before dropping the lock, even when
                // the fence for watches from the prior process has expired.
                watch.stop_selected = true;
                let request = match id {
                    WatchId::Request(route, corr) => Some((*route, *corr)),
                    WatchId::Recovered(key) => {
                        registered.insert(key.clone());
                        None
                    }
                };
                Some(WatchStop { request, signal })
            })
            .collect();
        drop(state);
        let stops = stops
            .into_iter()
            .filter(|watch| watch.signal.stop_for_session())
            .collect();
        (stops, registered, owns_fence)
    }

    /// Ask the watch answering `corr` on `route` to end now. False when no
    /// such watch is still waiting, or it was already asked.
    pub(super) fn request(&self, route: RouteChannel, corr: u64) -> bool {
        let signal = self.waiting(route, corr);
        signal.is_some_and(|signal| signal.request())
    }

    pub(super) fn waiting(
        &self,
        route: RouteChannel,
        corr: u64,
    ) -> Option<Arc<crate::commands::bash_watch::YieldSignal>> {
        self.lock()
            .watches
            .get(&WatchId::Request(route, corr))
            .and_then(|watch| watch.signal.upgrade())
            // The call's unsent reply can keep the signal after its watch ended.
            .filter(|signal| !signal.is_finished())
    }

    pub(super) fn held(
        &self,
        key: &ledger::Key,
    ) -> Option<Arc<crate::commands::bash_watch::YieldSignal>> {
        self.lock()
            .watches
            .get(&WatchId::Recovered(key.clone()))
            .and_then(|watch| watch.signal.upgrade())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, WatchState> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if Instant::now() >= self.recovery_until {
            state.recovery_fences.clear();
        }
        state
    }
}

#[cfg(test)]
use crate::commands::bash_watch::restart::{copy_watch_response, watch_is_held};
pub(crate) use crate::commands::bash_watch::restart::{
    watch_finished, watch_unknown, WatchRow, WatchWait,
};

pub(super) fn watch_can_hold(signal: &crate::commands::bash_watch::YieldSignal) -> bool {
    crate::commands::bash_watch::restart::reserve_watch_hold(signal)
}

/// Saves the hold of a reserved watch. When that fails while the route is open,
/// the reservation is released and the call's own reply still answers it. When
/// the route has ended, only the ledger row can carry the result, so the hold
/// is tried again until it is saved, and for a while after the watch has ended.
#[allow(clippy::too_many_arguments)]
pub(super) async fn hold_watch(
    metrics: Arc<super::DispatchPathMetrics>,
    signal: Arc<crate::commands::bash_watch::YieldSignal>,
    key: crate::db::call_ledger::Key,
    identity: &super::RouteIdentity,
    route: RouteChannel,
    corr: u64,
    ver: u8,
    flags: subc_protocol::Flags,
) -> Result<Option<super::WriterFrame>, super::SubcError> {
    let frame = restart_held_frame(ver, route, corr, flags, None)?;
    let retained: Arc<[u8]> = frame.body.clone().into();
    let structured = !matches!(identity.trust, super::BindTrust::Untrusted);
    let mut delay = HOLD_RETRY_FIRST;
    let mut expected_row = None;
    let mut give_up = None;
    loop {
        let (watch, row, body) = (signal.clone(), key.clone(), retained.clone());
        let metrics = metrics.clone();
        let expected = expected_row.take();
        let saved = tokio::task::spawn_blocking(move || {
            save_hold(&watch, row, structured, &body, expected, |key| {
                metrics.watch_yields.move_to_held(route, corr, key, &watch)
            })
        })
        .await
        .map_err(|_| super::SubcError::WriterClosed)?;
        let error = match saved {
            SavedHold::Done { owns_reply } => return Ok(owns_reply.then_some(frame)),
            SavedHold::Released(error) => {
                log::warn!("watch hold persistence failed: {error}");
                return Err(super::SubcError::WriterClosed);
            }
            SavedHold::Retry { error, row } => {
                expected_row = row;
                error
            }
        };
        if signal.is_finished()
            && Instant::now()
                >= *give_up.get_or_insert_with(|| {
                    Instant::now() + super::tool_provider::admission_close::SETTLE_BOUND
                })
        {
            log::warn!("watch hold persistence failed after its route ended: {error}");
            return Err(super::SubcError::WriterClosed);
        }
        tokio::time::sleep(delay).await;
        delay = (delay * 2).min(HOLD_RETRY_MAX);
    }
}

/// How long to wait before the next attempt to save the hold of a watch without
/// a route. The wait starts at the first value and doubles up to the second.
const HOLD_RETRY_FIRST: Duration = Duration::from_millis(100);
const HOLD_RETRY_MAX: Duration = Duration::from_secs(5);

enum SavedHold {
    /// Saved, or the call already has its final answer. `owns_reply` is false
    /// when something else answers the request.
    Done { owns_reply: bool },
    /// Not saved. The watch's own reply still answers the call.
    Released(String),
    /// Not saved, and the watch has no other way to answer. `row` is the call's
    /// row, once it could be read.
    Retry {
        error: String,
        row: Option<WatchRow>,
    },
}

/// One attempt to save a hold. `expected` is the call's row as an earlier
/// attempt found it: the key may name a later call by now, which must not be
/// put on hold.
fn save_hold(
    signal: &crate::commands::bash_watch::YieldSignal,
    key: ledger::Key,
    structured: bool,
    retained: &[u8],
    expected: Option<WatchRow>,
    claim_reply: impl FnOnce(&ledger::Key) -> bool,
) -> SavedHold {
    use crate::commands::bash_watch::restart;
    if let Some(expected) = &expected {
        match restart::running_watch_row(signal, &key) {
            Ok(Some(row)) if row.event_id == expected.event_id => {}
            Ok(_) => return SavedHold::Done { owns_reply: false },
            Err(error) => {
                let row = Some(expected.clone());
                return SavedHold::Retry { error, row };
            }
        }
    }
    let saved = restart::persist_watch_hold(
        signal,
        key.clone(),
        structured,
        retained,
        claim_reply,
        settle_watch,
    );
    let error = match saved {
        Ok(owns_reply) => return SavedHold::Done { owns_reply },
        Err(error) => error,
    };
    if restart::clear_watch_hold(signal) {
        return SavedHold::Released(error);
    }
    match expected.map_or_else(
        || restart::running_watch_row(signal, &key),
        |row| Ok(Some(row)),
    ) {
        Ok(None) => SavedHold::Done { owns_reply: false },
        Ok(row) => SavedHold::Retry { error, row },
        Err(_) => SavedHold::Retry { error, row: None },
    }
}

pub(super) fn restart_held_frame(
    ver: u8,
    route: RouteChannel,
    corr: u64,
    flags: subc_protocol::Flags,
    detail: Option<Value>,
) -> Result<super::WriterFrame, super::SubcError> {
    use cortexkit_role_tool_provider::result::held_reasons::RUNNING;
    let frame = super::wire::build_held_frame(ver, route, corr, flags, RUNNING, detail)?;
    let mut body: Value = serde_json::from_slice(&frame.body).map_err(super::SubcError::Json)?;
    body["held"]["yielded"] = serde_json::json!(true);
    subc_protocol::Frame::build_with_version(
        ver,
        frame.header.ty,
        flags,
        route.channel,
        route.epoch,
        corr,
        serde_json::to_vec(&body).map_err(super::SubcError::Json)?,
    )
    .map(|frame| super::WriterFrame::held(frame, RUNNING, true))
    .map_err(super::SubcError::FrameBuild)
}

pub(crate) fn settle_watch(
    wait: &WatchWait,
    row: &WatchRow,
    structured: bool,
    response: crate::protocol::Response,
) {
    let stored = (|| -> Result<(), String> {
        let (frame, source) = recorded_watch(wait, structured, response)?;
        let ctx = wait.ctx();
        let db = ctx.db().ok_or("Call ledger is unavailable")?;
        let outcome = ledger::outcome(&frame);
        settle_or_warn(|| {
            let conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
            row.settle(&conn, &frame, &outcome, source.as_deref())
                .map(|_| ())
        });
        Ok(())
    })();
    if let Err(error) = stored {
        log::warn!("held watch settlement failed: {error}");
    }
}

pub(super) fn recorded_watch(
    wait: &WatchWait,
    structured: bool,
    response: crate::protocol::Response,
) -> Result<(crate::db::call_ledger::RecordedFrame, Option<Vec<u8>>), String> {
    let ctx = wait.ctx();
    let request = wait.request();
    let root = ctx.config().project_root.clone().unwrap_or_default();
    let format =
        crate::subc_format::FormatContext::from_tool_call("bash_watch", &request.params, &root);
    let finalizer = |response: &mut crate::protocol::Response, text: &mut String| {
        crate::response_finalize::finalize_tool_response(
            response,
            text,
            &ctx,
            request.session(),
            "bash_watch",
            structured,
        );
    };
    let result = crate::run_tool_call::finish_tool_call_response(
        "bash_watch",
        &format,
        response,
        false,
        Some(&finalizer),
        None,
    );
    recorded_held_result(&result, structured)
}

/// The ledger form of `result` as the terminal entry of a call that already
/// sent a held reply: retained in full, then projected for its caller.
pub(super) fn recorded_held_result(
    result: &super::ToolCallResult,
    structured: bool,
) -> Result<(crate::db::call_ledger::RecordedFrame, Option<Vec<u8>>), String> {
    let mut outgoing = super::build_tool_response_frame(
        subc_protocol::PROTOCOL_VERSION,
        super::route_key(1, 1),
        1,
        super::control_flags(),
        result,
        super::wire::ToolResponsePolicy::for_retention(),
    )
    .map_err(|e| e.to_string())?;
    let source = outgoing
        .tool_result_source_for_retention()
        .map_err(|e| e.to_string())?;
    outgoing.project_tool_result().map_err(|e| e.to_string())?;
    let frame = crate::db::call_ledger::RecordedFrame {
        ty: outgoing.header.ty,
        body: outgoing.frame.body,
    };
    let frame = super::project_held_ledger_result(&frame, source.as_deref(), structured)?;
    Ok((frame, source))
}

/// When a saved watch can no longer be resumed, or `None` if it already can't
/// be: its own limit or its reply deadline passed, or it waits for a pattern
/// that could have matched while AFT was down.
fn resumable_until(saved: &Value, now_ms: i64) -> Option<i64> {
    let started_ms = saved["started_ms"].as_i64()?;
    let limit_ms = saved["limit_ms"]
        .as_u64()
        .filter(|limit| *limit <= MAX_RECOVERED_WATCH_LIFETIME.as_millis() as u64)?;
    let until = started_ms
        .checked_add(i64::try_from(limit_ms).ok()?)?
        .min(saved["deadline_ms"].as_i64()?);
    let pattern = &saved["params"]["pattern"];
    (started_ms <= now_ms && now_ms < until && !pattern.is_object() && !pattern.is_string())
        .then_some(until)
}

/// Watches saved by an earlier AFT process that no pass has claimed yet.
#[derive(Default)]
struct SavedWatches {
    /// Claimed for this process; the caller must resume or settle each one.
    claimed: Vec<(WatchRow, Value)>,
    /// Another project's watches whose result can no longer be known.
    expired: Vec<WatchRow>,
    /// When the first of the watches left for their own project expires.
    next_expiry_ms: Option<i64>,
}

impl SavedWatches {
    /// Claim the watches of `own_root` and sort the others. Only a watch's own
    /// project can find its task, so another project's running watch is left
    /// for that project to claim when it comes back.
    fn scan(db: &crate::db::DbMutex, own_root: Option<&std::path::Path>) -> rusqlite::Result<Self> {
        use crate::commands::bash_watch::restart::saved_project_root;
        let conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
        let conn =
            rusqlite::Transaction::new_unchecked(&conn, rusqlite::TransactionBehavior::Immediate)?;
        let mut stmt = conn.prepare("SELECT carrier,call_key,event_id,frame_body FROM call_ledger WHERE state='DispatchStarted' AND frame_body IS NOT NULL")?;
        let candidates = stmt
            .query_map([], |row| Ok((watch_row(row)?, row.get::<_, Vec<u8>>(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let now_ms = ledger::now_ms();
        let mut found = Self::default();
        for (row, bytes) in candidates {
            let Ok(mut body) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            if body.get("_aft_restart_watch").is_none()
                || body["_aft_watch_incarnation"] == ledger::provider_incarnation()
            {
                continue;
            }
            let saved = &body["_aft_restart_watch"];
            let own = own_root.is_some_and(|own| {
                saved_project_root(saved).is_none_or(|root| root.as_path() == own)
            });
            if !own {
                match resumable_until(saved, now_ms) {
                    None => found.expired.push(row),
                    Some(until) => {
                        found.next_expiry_ms =
                            Some(found.next_expiry_ms.map_or(until, |next| next.min(until)));
                    }
                }
                continue;
            }
            // Keep the original incarnation visible while the recovery scan
            // has claimed the record but has not yet registered its wait.
            let incarnation = body["_aft_watch_incarnation"].clone();
            if let Some(checkpoint) = body["_aft_restart_watch"].as_object_mut() {
                checkpoint
                    .entry("origin_incarnation")
                    .or_insert(incarnation);
            }
            body["_aft_watch_incarnation"] = serde_json::json!(ledger::provider_incarnation());
            ledger::refresh_watch_hold(&conn, &row.key, &body.to_string().into_bytes())?;
            found.claimed.push((row, body));
        }
        drop(stmt);
        conn.commit()?;
        Ok(found)
    }

    /// Settle every unclaimed watch that has expired, whichever project it
    /// belongs to. Returns when the next one expires.
    fn settle_due(db: &crate::db::DbMutex) -> rusqlite::Result<Option<i64>> {
        let found = Self::scan(db, None)?;
        found.settle_expired(db)?;
        Ok(found.next_expiry_ms)
    }

    /// End the other projects' watches that nothing can resume. Their own
    /// project may be settling them at the same time; the first one wins.
    fn settle_expired(&self, db: &crate::db::DbMutex) -> rusqlite::Result<()> {
        for row in &self.expired {
            settle_unknown_watch(db, row)?;
        }
        Ok(())
    }
}

/// Reads a row selected as `carrier,call_key,event_id`, in that order.
fn watch_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<WatchRow> {
    Ok(WatchRow {
        key: ledger::Key {
            carrier: row.get(0)?,
            call_key: row.get(1)?,
        },
        event_id: row.get(2)?,
    })
}

fn settle_unknown_watch(db: &crate::db::DbMutex, row: &WatchRow) -> rusqlite::Result<()> {
    let conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
    row.settle_unknown(&conn).map(|_| ())
}

fn settle_stopped_watch(db: &crate::db::DbMutex, row: &WatchRow) {
    settle_or_warn(|| {
        let conn = db.lock().map_err(|_| rusqlite::Error::InvalidQuery)?;
        row.settle_cancelled(&conn).map(|_| ())
    });
}

/// Settle a watch that this process held, claimed or stopped. Nothing would
/// settle it later, so the write itself has to outlast a busy database.
fn settle_or_warn(settle: impl FnMut() -> rusqlite::Result<()>) {
    use super::tool_provider::admission_close::{retry_busy, SETTLE_BOUND};
    if let Err(error) = retry_busy(SETTLE_BOUND, settle) {
        log::warn!("held watch settlement failed: {error}");
    }
}

/// Recreate only this project's waits whose original deadline is still
/// knowable. If a timer or pattern could have fired while AFT was down,
/// reporting a fresh wait's result would invent an outcome; retain the existing
/// unknown-outcome result. Returns when the first watch left for another
/// project expires. An error means nothing was claimed: run the pass again.
pub(super) fn recover_watches(
    ctx: Arc<crate::context::AppContext>,
    watches: &WatchYields,
) -> rusqlite::Result<Option<i64>> {
    recover_watches_with_fence_observer(ctx, watches, |_| {})
}

fn recover_watches_with_fence_observer(
    ctx: Arc<crate::context::AppContext>,
    watches: &WatchYields,
    on_fenced: impl Fn(&ledger::Key),
) -> rusqlite::Result<Option<i64>> {
    let Some(db) = ctx.db() else {
        return Ok(None);
    };
    let own_root = crate::commands::bash_watch::restart::canonical_root(
        &ctx.config().project_root.clone().unwrap_or_default(),
    );
    let found = SavedWatches::scan(&db, Some(&own_root))?;
    let mut next_expiry_ms = found.next_expiry_ms;
    if let Err(error) = found.settle_expired(&db) {
        // The claimed watches below still have to resume. Those not settled
        // here are found again by the scan that this makes due at once.
        log::warn!("expired held watch was not settled: {error}");
        next_expiry_ms = Some(ledger::now_ms());
    }
    for (row, body) in found.claimed {
        let key = &row.key;
        let saved = &body["_aft_restart_watch"];
        let now_ms = ledger::now_ms();
        let timing = (|| {
            resumable_until(saved, now_ms)?;
            let started_ms = saved["started_ms"].as_i64()?;
            let deadline_ms = saved["deadline_ms"].as_i64()?;
            let limit_ms = saved["limit_ms"].as_u64()?;
            if saved["worker_limit_ms"]
                != crate::commands::bash_orchestrate::worker_wait_max_ms(&ctx)
                || saved["primary_cap_ms"] != ctx.config().bash.watch_sync_max_ms
            {
                return None;
            }
            let now = std::time::Instant::now();
            Some((
                crate::blocking_wait::ReplyBudget::with_deadline(
                    now.checked_sub(std::time::Duration::from_millis(
                        (now_ms - started_ms) as u64,
                    ))?,
                    now.checked_add(std::time::Duration::from_millis(
                        (deadline_ms - now_ms) as u64,
                    ))?,
                ),
                limit_ms,
            ))
        })();
        let Some((budget, limit_ms)) = timing else {
            settle_or_warn(|| settle_unknown_watch(&db, &row));
            continue;
        };
        let request = crate::protocol::RawRequest {
            id: saved["id"].as_str().unwrap_or_default().to_owned(),
            command: "bash_watch".into(),
            lsp_hints: None,
            session_id: saved["session"].as_str().map(str::to_owned),
            params: saved["params"].clone(),
        };
        let signal = Arc::new(crate::commands::bash_watch::YieldSignal::default());
        crate::commands::bash_watch::restart::recover_watch_hold(
            &signal,
            row.clone(),
            body["_aft_include_structured"] == true,
            WatchWait::new(ctx.clone(), request.clone(), budget, limit_ms),
        );
        let principal = serde_json::from_value(saved["principal"].clone());
        let Ok(principal) = principal else {
            watch_unknown(&signal);
            continue;
        };
        if !watches.track(
            WatchId::Recovered(key.clone()),
            super::stop_session::key_for_principal(&principal),
            &signal,
        ) {
            on_fenced(key);
            settle_stopped_watch(&db, &row);
            continue;
        }
        let outcome = crate::sandbox_spawn::with_authenticated_principal(principal, || {
            crate::commands::bash_watch::handle_deferred_yieldable(
                &request,
                ctx.clone(),
                budget,
                saved["observation_only"] == true,
                Some(signal.clone()),
                None,
            )
        });
        if let crate::response_finalize::DispatchOutcome::Immediate(response) = outcome {
            watch_finished(&signal, &response);
        }
    }
    Ok(next_expiry_ms)
}

pub(super) enum RecordedWatchStop {
    Found,
    Stopped,
    AlreadyFinished,
}

/// Look up held watches left by a previous provider. Stop has blocked the
/// owner's recovery from resuming them, so `cancel` may settle the ones found.
/// Reporting them first keeps each one in the stop's answer.
pub(super) fn observe_unregistered_watch_stops(
    database: &std::path::Path,
    session: &SessionKey,
    registered: &HashSet<ledger::Key>,
    owns_fence: bool,
    deadline: Instant,
    cancel: impl FnOnce(&[WatchRow]),
    mut report: impl FnMut(&ledger::Key, RecordedWatchStop),
) -> rusqlite::Result<()> {
    if !database.is_file() || Instant::now() >= deadline {
        return Ok(());
    }
    let conn = rusqlite::Connection::open_with_flags(
        database,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )?;
    conn.busy_timeout(Duration::from_millis(100))?;
    let mut found = {
        let mut stmt = conn.prepare("SELECT carrier,call_key,event_id,frame_body FROM call_ledger WHERE state='DispatchStarted' AND frame_body IS NOT NULL")?;
        let rows = stmt.query_map([], |row| Ok((watch_row(row)?, row.get::<_, Vec<u8>>(3)?)))?;
        let mut found = Vec::new();
        for row in rows {
            if Instant::now() >= deadline {
                break;
            }
            let (row, bytes) = row?;
            if registered.contains(&row.key) {
                continue;
            }
            let Ok(body) = serde_json::from_slice::<Value>(&bytes) else {
                continue;
            };
            let Some(saved) = body.get("_aft_restart_watch") else {
                continue;
            };
            let origin = saved
                .get("origin_incarnation")
                .unwrap_or(&body["_aft_watch_incarnation"]);
            if origin == ledger::provider_incarnation() {
                continue;
            }
            let Ok(principal) = serde_json::from_value(saved["principal"].clone()) else {
                continue;
            };
            if super::stop_session::key_for_principal(&principal).as_ref() == Some(session) {
                report(&row.key, RecordedWatchStop::Found);
                found.push(row);
            }
        }
        found
    };
    if owns_fence {
        cancel(&found);
    }
    while !found.is_empty() && Instant::now() < deadline {
        found.retain(|watch| {
            if Instant::now() >= deadline {
                return true;
            }
            let Ok(row) = ledger::get(&conn, &watch.key) else {
                return true;
            };
            // A settled row is removed once its result is acknowledged, and a
            // later call may then reuse the key. Either way the watch is over.
            let outcome = match row.filter(|row| row.event_id == watch.event_id) {
                Some(row) if row.state != ledger::State::Settled => return true,
                Some(row) if owns_fence && row.outcome.as_deref() == Some("cancelled") => {
                    RecordedWatchStop::Stopped
                }
                _ => RecordedWatchStop::AlreadyFinished,
            };
            report(&watch.key, outcome);
            false
        });
        if !found.is_empty() {
            std::thread::sleep(
                Duration::from_millis(20).min(deadline.saturating_duration_since(Instant::now())),
            );
        }
    }
    Ok(())
}

pub(super) fn schedule_recovery(
    ctx: Arc<crate::context::AppContext>,
    metrics: Arc<super::DispatchPathMetrics>,
) {
    let project = Arc::downgrade(&ctx);
    let mut current = Some(ctx);
    let mut delay = SCAN_RETRY_FIRST;
    tokio::spawn(async move {
        // A failed pass claimed nothing, so the project's own watches still
        // wait for it. Retry without keeping an evicted project alive.
        while let Some(ctx) = current.take().or_else(|| project.upgrade()) {
            let recovery = metrics.clone();
            let pass = tokio::task::spawn_blocking(move || {
                let db = ctx.db()?;
                Some((db, recover_watches(ctx, &recovery.watch_yields)))
            })
            .await;
            match pass {
                Ok(Some((db, Ok(Some(expiry_ms))))) => {
                    return settle_abandoned_watches(db, metrics, expiry_ms).await;
                }
                Ok(Some((_, Err(error)))) => {
                    log::warn!("held watch recovery failed and will be retried: {error}");
                    tokio::time::sleep(delay).await;
                    delay = (delay * 2).min(SCAN_RETRY_MAX);
                }
                Ok(Some((_, Ok(None))) | None) | Err(_) => return,
            }
        }
    });
}

/// The delay after a failed scan of the saved watches doubles between these.
const SCAN_RETRY_FIRST: Duration = Duration::from_secs(1);
const SCAN_RETRY_MAX: Duration = Duration::from_secs(30);

/// A project that never comes back can't settle its watches. Settle each watch
/// when it expires, so no caller is left waiting. A scan that fails, for
/// example because another process holds the database, is retried until it works.
async fn settle_abandoned_watches(
    db: Arc<crate::db::DbMutex>,
    metrics: Arc<super::DispatchPathMetrics>,
    expiry_ms: i64,
) {
    use std::sync::atomic::Ordering;
    let until = |expiry_ms: i64| {
        Duration::from_millis(u64::try_from(expiry_ms - ledger::now_ms()).unwrap_or(0))
    };
    let settling = &metrics.watch_yields.settling_abandoned;
    if settling.swap(true, Ordering::SeqCst) {
        return;
    }
    let mut wait = until(expiry_ms);
    let mut retry = SCAN_RETRY_FIRST;
    loop {
        tokio::time::sleep(wait).await;
        let db = db.clone();
        let next = tokio::task::spawn_blocking(move || SavedWatches::settle_due(&db)).await;
        match next {
            Ok(Ok(Some(expiry_ms))) => {
                wait = until(expiry_ms);
                retry = SCAN_RETRY_FIRST;
            }
            Ok(Err(error)) => {
                log::warn!("held watch settlement failed and will be retried: {error}");
                wait = retry;
                retry = (retry * 2).min(SCAN_RETRY_MAX);
            }
            Ok(Ok(None)) | Err(_) => break,
        }
    }
    settling.store(false, Ordering::SeqCst);
}

/// Settle a stopped session's saved watches as cancelled. Stop has already
/// blocked every project from resuming them, and the project that owns them may
/// never come back to do this itself.
pub(super) fn cancel_stopped_watches(executor: &super::Executor, watches: &[WatchRow]) {
    if watches.is_empty() {
        return;
    }
    // Every project shares one ledger database, so any project's context will do.
    if let Some(db) = executor.actor_contexts().iter().find_map(|ctx| ctx.db()) {
        for watch in watches {
            settle_stopped_watch(&db, watch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn recovery_context(
        root: &std::path::Path,
        storage: &std::path::Path,
    ) -> Arc<crate::context::AppContext> {
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config {
                project_root: Some(root.into()),
                storage_dir: Some(storage.into()),
                harness: Some(crate::harness::Harness::Runner),
                experimental_bash_background: true,
                ..Default::default()
            },
        ));
        ctx.update_config(|config| config.sandbox.profile.head = crate::config::SandboxMode::Off);
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&storage.join("aft.db")).unwrap(),
        ));
        ctx.set_db(db.clone());
        ctx.bash_background()
            .set_harness(crate::harness::Harness::Runner);
        ctx.bash_background().set_db_pool(db);
        ctx
    }

    fn ledger_row(ctx: &crate::context::AppContext, key: &ledger::Key) -> WatchRow {
        let db = ctx.db().unwrap();
        let row = ledger::get(&db.lock().unwrap(), key).unwrap().unwrap();
        WatchRow {
            key: row.key,
            event_id: row.event_id,
        }
    }

    /// The watch is settled and acknowledged, and a later call that is still
    /// running reuses its key.
    fn reuse_key(ctx: &crate::context::AppContext, key: &ledger::Key) {
        let db = ctx.db().unwrap();
        let conn = db.lock().unwrap();
        let result = ledger::unknown_held_result();
        assert!(ledger::settle(&conn, key, &result, "ok", None, ledger::now_ms()).unwrap());
        assert!(ledger::drop_entry(&conn, key).unwrap());
        let state = ledger::State::DispatchStarted;
        ledger::admit(&conn, key, "later", None, state).unwrap();
    }

    fn assert_later_call_runs(ctx: &crate::context::AppContext, key: &ledger::Key) {
        let db = ctx.db().unwrap();
        let row = ledger::get(&db.lock().unwrap(), key).unwrap().unwrap();
        assert_eq!(row.digest, "later");
        assert_eq!(row.state, ledger::State::DispatchStarted, "{row:?}");
    }

    struct LiveHeldWatch {
        _dir: tempfile::TempDir,
        ctx: Arc<crate::context::AppContext>,
        watches: WatchYields,
        owner: SessionKey,
        key: ledger::Key,
        scope: ledger::ScopeIdentity,
        route: RouteChannel,
        signal: Arc<crate::commands::bash_watch::YieldSignal>,
    }

    impl LiveHeldWatch {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let ctx = recovery_context(dir.path(), &dir.path().join("storage"));
            let watches = WatchYields::default();
            let owner = SessionKey::new("direct", "runner", "session");
            let key = ledger::Key {
                carrier: "runner".into(),
                call_key: "live-watch".into(),
            };
            let scope = ledger::ScopeIdentity {
                owner: "direct".into(),
                scope_ref: "watch".into(),
                scope_epoch: 1,
            };
            let route = crate::subc::route_key(4, 1);
            let signal = watches.register(route, 9, Some(owner.clone()));
            let request = serde_json::from_value(json!({
                "id":"watch", "command":"bash_watch", "task_id":"bash-live"
            }))
            .unwrap();
            ledger::admit(
                &ctx.db().unwrap().lock().unwrap(),
                &key,
                "digest",
                Some(&scope),
                ledger::State::DispatchStarted,
            )
            .unwrap();
            crate::commands::bash_watch::restart::recover_watch_hold(
                &signal,
                ledger_row(&ctx, &key),
                true,
                WatchWait::new(
                    ctx.clone(),
                    request,
                    crate::blocking_wait::ReplyBudget::new(Instant::now(), None),
                    3000,
                ),
            );
            Self {
                _dir: dir,
                ctx,
                watches,
                owner,
                key,
                scope,
                route,
                signal,
            }
        }

        fn commit_hold(&self) -> bool {
            crate::commands::bash_watch::restart::persist_watch_hold(
                &self.signal,
                self.key.clone(),
                true,
                br#"{"held":{"reason":"running","yielded":true}}"#,
                |key| self.watches.move_to_held(self.route, 9, key, &self.signal),
                |_, _, _, _| panic!("the watch has not finished"),
            )
            .unwrap()
        }
    }

    #[test]
    fn stop_before_live_hold_keeps_only_the_original_reply_and_cancels_the_ledger() {
        let fixture = LiveHeldWatch::new();
        let (stops, registered, _) = fixture.watches.stop_session_with_registered(&fixture.owner);
        assert_eq!(stops.len(), 1);
        assert_eq!(stops[0].request, Some((fixture.route, 9)));
        assert!(registered.is_empty());
        assert!(
            !fixture.commit_hold(),
            "stop already owns the original reply"
        );
        assert!(fixture.watches.held(&fixture.key).is_none());
        let db = fixture.ctx.db().unwrap();
        let row = ledger::get(&db.lock().unwrap(), &fixture.key)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, ledger::State::Settled);
        let frame = row.frame.unwrap();
        assert_eq!(frame.ty, subc_protocol::FrameType::Error);
        assert_eq!(
            serde_json::from_slice::<Value>(&frame.body).unwrap()["code"],
            "cancelled"
        );
    }

    #[test]
    fn stop_after_live_hold_gets_only_the_durable_watch_witness() {
        let fixture = LiveHeldWatch::new();
        assert!(fixture.commit_hold());
        assert!(fixture.watches.waiting(fixture.route, 9).is_none());
        let (stops, registered, _) = fixture.watches.stop_session_with_registered(&fixture.owner);
        assert_eq!(stops.len(), 1);
        assert!(
            stops[0].request.is_none(),
            "do not answer the original correlation again"
        );
        assert!(Arc::ptr_eq(&stops[0].signal, &fixture.signal));
        assert_eq!(registered, HashSet::from([fixture.key]));
    }

    /// Another AFT process can settle a watch that this one still waits for.
    #[test]
    fn a_held_watch_that_ends_late_spares_a_later_call_that_reused_the_key() {
        crate::subc::lower_hooks::register();
        type End = fn(&crate::commands::bash_watch::YieldSignal);
        let ends: [(&str, End); 3] = [
            ("completed", |signal| {
                let done = json!({"output":"done", "status":"completed"});
                let done = crate::protocol::Response::success("watch", done);
                assert!(watch_finished(signal, &done));
            }),
            ("failed", |signal| {
                let failed = crate::protocol::Response::error("watch", "failed", "failed");
                assert!(watch_finished(signal, &failed));
            }),
            ("unknown", watch_unknown),
        ];
        // A watch resumed after a restart, and one this process put on hold.
        for held_here in [false, true] {
            for (name, end) in &ends {
                let settled = LiveHeldWatch::new();
                let reused = LiveHeldWatch::new();
                for fixture in [&settled, &reused] {
                    if held_here {
                        assert!(fixture.commit_hold());
                    }
                }
                end(&settled.signal);
                let db = settled.ctx.db().unwrap();
                let row = ledger::get(&db.lock().unwrap(), &settled.key).unwrap();
                assert_eq!(row.unwrap().state, ledger::State::Settled, "{name}");

                reuse_key(&reused.ctx, &reused.key);
                end(&reused.signal);
                assert_later_call_runs(&reused.ctx, &reused.key);
            }
        }
    }

    /// Nothing would settle the row later, so a result that meets a busy
    /// database must wait for it.
    #[test]
    fn a_held_watch_settles_after_the_database_was_busy_at_its_end() {
        crate::subc::lower_hooks::register();
        let fixture = LiveHeldWatch::new();
        assert!(fixture.commit_hold());
        let writer = block_ledger_writes(&fixture.ctx, &fixture._dir.path().join("storage"));
        std::thread::scope(|threads| {
            threads.spawn(|| {
                let done = json!({"output":"done", "status":"completed"});
                let done = crate::protocol::Response::success("watch", done);
                assert!(watch_finished(&fixture.signal, &done));
            });
            std::thread::sleep(Duration::from_millis(500));
            drop(writer);
        });
        let db = fixture.ctx.db().unwrap();
        let row = ledger::get(&db.lock().unwrap(), &fixture.key).unwrap();
        assert_eq!(row.unwrap().state, ledger::State::Settled);
    }

    #[test]
    fn held_release_after_live_hold_finds_the_original_signal_by_durable_key() {
        let fixture = LiveHeldWatch::new();
        assert!(
            crate::subc::held_release::held_watch_signal(&fixture.watches, &fixture.key).is_err()
        );
        assert!(fixture.commit_hold());
        let db = fixture.ctx.db().unwrap();
        let conn = db.lock().unwrap();
        assert_eq!(
            ledger::held_release_target(&conn, &fixture.key, &fixture.scope).unwrap(),
            Some(ledger::HeldReleaseTarget::Watch("bash-live".into()))
        );
        let mut other_scope = fixture.scope.clone();
        other_scope.owner = "other".into();
        assert_eq!(
            ledger::held_release_target(&conn, &fixture.key, &other_scope).unwrap(),
            None,
        );
        drop(conn);
        let signal =
            crate::subc::held_release::held_watch_signal(&fixture.watches, &fixture.key).unwrap();
        assert!(Arc::ptr_eq(&signal, &fixture.signal));
        assert!(crate::commands::bash_watch::restart::request_watch_release(
            &signal,
            Box::new(|_, _, _, _| true),
        ));
        let other = ledger::Key {
            carrier: "other".into(),
            ..fixture.key
        };
        assert!(matches!(
            crate::subc::held_release::held_watch_signal(&fixture.watches, &other),
            Err(YieldAnswer::NotYieldable(NotYieldable::NotWaiting))
        ));
    }

    #[test]
    fn runner_restart_watch_late_result_is_byte_identical_to_an_ordinary_final_frame() {
        use crate::db::call_ledger as ledger;
        let dir = tempfile::tempdir().unwrap();
        let ctx = recovery_context(dir.path(), &dir.path().join("storage"));
        let request = serde_json::from_value(json!({"id":"watch", "command":"bash_watch", "session_id":"worker", "task_id":"bash-fixture", "timeout_ms":3000})).unwrap();
        let wait = WatchWait::new(
            ctx.clone(),
            request,
            crate::blocking_wait::ReplyBudget::new(std::time::Instant::now(), None),
            3000,
        );
        let key = ledger::Key {
            carrier: "broca".into(),
            call_key: "watch".into(),
        };
        let scope = ledger::ScopeIdentity {
            owner: "core".into(),
            scope_ref: "worker".into(),
            scope_epoch: 1,
        };
        ledger::admit(
            &ctx.db().unwrap().lock().unwrap(),
            &key,
            "digest",
            Some(&scope),
            ledger::State::DispatchStarted,
        )
        .unwrap();
        let response = crate::protocol::Response::success(
            "watch",
            json!({"output":"real watch output", "status":"completed", "waited":{"elapsed_ms":123,"limit_ms":3000,"reason":"exited"}}),
        );
        let format = crate::subc_format::FormatContext::from_tool_call(
            "bash_watch",
            &wait.request().params,
            dir.path(),
        );
        let finalizer = |response: &mut crate::protocol::Response, text: &mut String| {
            crate::response_finalize::finalize_tool_response(
                response,
                text,
                &ctx,
                "worker",
                "bash_watch",
                true,
            );
        };
        let ordinary = crate::run_tool_call::finish_tool_call_response(
            "bash_watch",
            &format,
            copy_watch_response(&response),
            false,
            Some(&finalizer),
            None,
        );
        let mut ordinary = super::super::build_tool_response_frame(
            subc_protocol::PROTOCOL_VERSION,
            super::super::route_key(1, 1),
            1,
            super::super::control_flags(),
            &ordinary,
            super::super::wire::ToolResponsePolicy::for_retention(),
        )
        .unwrap();
        ordinary.project_tool_result().unwrap();
        settle_watch(&wait, &ledger_row(&ctx, &key), true, response);
        let row = ledger::get(&ctx.db().unwrap().lock().unwrap(), &key)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, ledger::State::Settled);
        assert_eq!(row.frame.unwrap().body, ordinary.frame.body);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_session_ends_a_restart_held_watch_without_killing_the_foreign_task() {
        stop_recovered_watch(false, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_session_reports_a_recorded_watch_not_yet_registered_by_recovery() {
        use crate::db::call_ledger as ledger;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let storage = dir.path().join("storage");
        std::fs::create_dir_all(&root).unwrap();
        let ctx = recovery_context(&root, &storage);
        let owner = SessionKey::new("direct", "runner", "saved-watch-owner");
        for (harness, carrier) in [("runner", "own-watch"), ("broca", "other-watch")] {
            let principal = crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
                trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
                route_channel: 8,
                route_epoch: 1,
                project_root: root.clone(),
                harness: harness.into(),
                session_id: owner.session.clone(),
                principal_id: Some(owner.principal.clone()),
            };
            let request = serde_json::from_value(serde_json::json!({"id":"watch", "command":"bash_watch", "session_id":owner.session, "task_id":"bash-fixture", "timeout_ms":10000})).unwrap();
            let wait = crate::sandbox_spawn::with_authenticated_principal(principal, || {
                WatchWait::new(
                    ctx.clone(),
                    request,
                    crate::blocking_wait::ReplyBudget::with_deadline(
                        Instant::now(),
                        Instant::now() + Duration::from_secs(10),
                    ),
                    10000,
                )
            });
            let held = serde_json::json!({"content":[{"type":"text","text":""}],"held":{"reason":"running","yielded":true},"_aft_restart_watch":wait.checkpoint(),"_aft_watch_incarnation":"previous-provider"});
            let key = ledger::Key {
                carrier: carrier.into(),
                call_key: "saved-watch".into(),
            };
            let scope = ledger::ScopeIdentity {
                owner: "direct".into(),
                scope_ref: "saved-watch".into(),
                scope_epoch: 1,
            };
            let db = ctx.db().unwrap();
            let conn = db.lock().unwrap();
            ledger::admit(
                &conn,
                &key,
                "digest",
                Some(&scope),
                ledger::State::DispatchStarted,
            )
            .unwrap();
            ledger::hold_watch(&conn, &key, &serde_json::to_vec(&held).unwrap()).unwrap();
        }
        let reply = crate::subc::stop_session::stop_shells(
            Arc::new(crate::context::Executor::new()),
            storage.clone(),
            owner.clone(),
            crate::bash_background::persistence::unix_millis(),
            tokio::time::Instant::now() + Duration::from_millis(500),
            Vec::new(),
        )
        .await;
        assert_eq!(reply.items.len(), 1, "{reply:?}");
        assert_eq!(reply.items[0].kind, "call");
        assert_eq!(reply.items[0].outcome, "could_not_stop");
        assert_eq!(
            reply.items[0].reason.as_deref(),
            Some("The tool call has not confirmed that it stopped.")
        );

        let watches = WatchYields::default();
        let (_, registered, owns_fence) = watches.stop_session_with_registered(&owner);
        let (report, mut observations) = tokio::sync::mpsc::unbounded_channel();
        let lookup = tokio::task::spawn_blocking(move || {
            observe_unregistered_watch_stops(
                &storage.join("aft.db"),
                &owner,
                &registered,
                owns_fence,
                Instant::now() + Duration::from_secs(3),
                |_| {},
                |key, result| {
                    let _ = report.send((key.clone(), result));
                },
            )
        });
        let (key, state) = observations.recv().await.unwrap();
        assert_eq!(key.carrier, "own-watch");
        assert!(matches!(state, RecordedWatchStop::Found));
        recover_watches(ctx, &watches).unwrap();
        let (key, state) = observations.recv().await.unwrap();
        assert_eq!(key.carrier, "own-watch");
        assert!(matches!(state, RecordedWatchStop::Stopped));
        lookup.await.unwrap().unwrap();
        assert!(observations.recv().await.is_none());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn stop_session_fences_a_watch_before_recovery_registers_it() {
        stop_recovered_watch(true, false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_release_refuses_watch_fenced_before_recovery() {
        stop_recovered_watch(true, true).await;
    }

    #[cfg(unix)]
    async fn stop_recovered_watch(stop_before_registration: bool, check_held_release: bool) {
        use crate::bash_background::{TaskIdentity, TaskIdentityAuth};
        use crate::db::call_ledger as ledger;
        crate::subc::lower_hooks::register();
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        std::fs::create_dir_all(&root).unwrap();
        let ctx = recovery_context(&root, &dir.path().join("storage"));
        let observer = crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
            trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
            route_channel: 8,
            route_epoch: 1,
            project_root: root,
            harness: "runner".into(),
            session_id: "observer".into(),
            principal_id: Some("direct".into()),
        };
        // Observation uses the canonical task harness. The raw alias is a
        // different stop-session key and must not let the observer kill it.
        let mut launcher = observer.clone();
        if let crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind { harness, .. } =
            &mut launcher
        {
            *harness = "broca".into();
        }
        let request = serde_json::from_value(json!({"id":"launch", "command":"bash", "session_id":"observer", "params":{"command":"sleep 20", "background":true}})).unwrap();
        let launched = crate::sandbox_spawn::with_authenticated_principal(launcher, || {
            crate::commands::bash::handle(&request, &ctx)
        });
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap();
        let task_identity = TaskIdentity::from_principal(&observer).unwrap();
        assert!(ctx
            .bash_background()
            .session_stop_tasks(&task_identity, "runner", u64::MAX)
            .is_empty());
        let key = ledger::Key {
            carrier: "observer".into(),
            call_key: "pending-watch".into(),
        };
        let scope = ledger::ScopeIdentity {
            owner: "direct".into(),
            scope_ref: "watch".into(),
            scope_epoch: 1,
        };
        let request = serde_json::from_value(json!({"id":"watch", "command":"bash_watch", "session_id":"observer", "task_id":task, "timeout_ms":10000})).unwrap();
        let wait = crate::sandbox_spawn::with_authenticated_principal(observer, || {
            WatchWait::new(
                ctx.clone(),
                request,
                crate::blocking_wait::ReplyBudget::with_deadline(
                    std::time::Instant::now(),
                    std::time::Instant::now() + std::time::Duration::from_secs(10),
                ),
                10000,
            )
            .with_observation_only(true)
        });
        let held = json!({"content":[{"type":"text","text":""}],"held":{"reason":"running","yielded":true},"_aft_restart_watch":wait.checkpoint(),"_aft_watch_incarnation":"old-process","_aft_include_structured":true});
        let db = ctx.db().unwrap();
        {
            let conn = db.lock().unwrap();
            ledger::admit(
                &conn,
                &key,
                "digest",
                Some(&scope),
                ledger::State::DispatchStarted,
            )
            .unwrap();
            ledger::hold_watch(&conn, &key, &serde_json::to_vec(&held).unwrap()).unwrap();
        }
        let watches = WatchYields::default();
        let foreign = cortexkit_role_tool_provider::stop_session::SessionKey::new(
            "direct", "broca", "observer",
        );
        let observer = cortexkit_role_tool_provider::stop_session::SessionKey::new(
            "direct", "runner", "observer",
        );
        if stop_before_registration {
            assert!(watches.stop_session(&observer).is_empty());
        }
        if check_held_release {
            let refused = std::cell::Cell::new(false);
            recover_watches_with_fence_observer(ctx.clone(), &watches, |fenced_key| {
                assert_eq!(fenced_key, &key);
                // The recovered signal still lives, and the ledger still describes
                // a held watch. A lookup outside the fence could release it here.
                assert_eq!(
                    ledger::held_release_target(&db.lock().unwrap(), &key, &scope).unwrap(),
                    Some(ledger::HeldReleaseTarget::Watch(task.to_owned()))
                );
                assert!(matches!(
                    crate::subc::held_release::held_watch_signal(&watches, fenced_key),
                    Err(YieldAnswer::NotYieldable(NotYieldable::NotWaiting))
                ));
                refused.set(true);
            })
            .unwrap();
            assert!(refused.get(), "recovery must reach the fence");
        } else {
            recover_watches(ctx.clone(), &watches).unwrap();
        }
        assert!(watches.stop_session(&foreign).is_empty());
        let stops = watches.stop_session(&observer);
        if stop_before_registration {
            assert!(stops.is_empty(), "the fenced watch never registered");
        } else {
            assert_eq!(stops.len(), 1);
            assert!(stops[0].request.is_none());
            tokio::time::timeout(
                Duration::from_secs(3),
                stops[0].signal.wait_until_finished(),
            )
            .await
            .expect("the registered watch ends");
        }
        let settlement_bound = std::time::Duration::from_secs(3);
        let settlement_started = tokio::time::Instant::now();
        let row = tokio::time::timeout(std::time::Duration::from_secs(15), async {
            loop {
                if let Some(row) = ledger::get(&db.lock().unwrap(), &key)
                    .unwrap()
                    .filter(|row| row.state == ledger::State::Settled)
                {
                    break row;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stop settles the recovered watch");
        let elapsed = settlement_started.elapsed();
        assert!(
            elapsed < settlement_bound,
            "stopped watch settled in {elapsed:?}; expected less than {settlement_bound:?} without waiting for its timeout"
        );
        let body: Value = serde_json::from_slice(&row.frame.unwrap().body).unwrap();
        if stop_before_registration {
            assert_eq!(body["code"], "cancelled", "{body}");
        } else {
            assert_ne!(body["isError"], true, "{body}");
        }
        assert_eq!(
            ctx.bash_background()
                .observed_status(task, "observer", 0)
                .unwrap()
                .info
                .status,
            crate::protocol::BgTaskStatus::Running
        );
        assert!(ctx.bash_background().kill(task, "observer").is_ok());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runner_restart_watch_reattaches_after_aft_restart_without_resetting_its_timer() {
        const CHILD: &str = "AFT_TEST_HELD_RESTART_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // An unsandboxed command inherits the daemon environment. Run the
            // fixture in a child test process without ambient credentials.
            let test = concat!(
                module_path!(),
                "::runner_restart_watch_reattaches_after_aft_restart_without_resetting_its_timer"
            );
            let mut command = std::process::Command::new(std::env::current_exe().unwrap());
            for key in aft_base::test_env::secret_named_environment_keys(
                aft_base::log_redact::is_secret_environment_key,
            ) {
                command.env_remove(key);
            }
            let output = command
                .args(["--exact", test.split_once("::").unwrap().1, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success()
                    && stdout
                        .lines()
                        .any(|line| line.starts_with("test result: ok. 1 passed;")),
                "{stdout}\n{}",
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
        crate::subc::lower_hooks::register();
        use crate::db::call_ledger as ledger;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("project");
        let storage = dir.path().join("storage");
        std::fs::create_dir_all(&root).unwrap();
        let old = recovery_context(&root, &storage);
        let release = root.join("release");
        let command = format!(
            "{}; echo restart-released",
            crate::test_gate::gate(&format!("'{}'", release.display()), "sleep 0.02")
        );
        let req = serde_json::from_value(json!({"id":"launch", "command":"bash", "session_id":"restart-worker", "params":{"command":command,"background":true,"timeout":20000}})).unwrap();
        let launched = crate::commands::bash::handle(&req, &old);
        assert!(launched.success, "{launched:?}");
        let task = launched.data["task_id"].as_str().unwrap().to_owned();
        let metadata = crate::bash_background::persistence::read_task(
            &old.bash_background()
                .task_json_path(&task, "restart-worker")
                .unwrap(),
        )
        .unwrap();
        struct StopChild(i32);
        impl Drop for StopChild {
            fn drop(&mut self) {
                let _ = aft_base::process::terminate_pgid(self.0, None);
            }
        }
        let _stop = StopChild(metadata.pgid.unwrap());
        assert_eq!(metadata.completion_has_env_secrets, Some(false));
        let watch: crate::protocol::RawRequest = serde_json::from_value(json!({"id":"watch", "command":"bash_watch", "session_id":"restart-worker", "task_id":task,"timeout_ms":3000})).unwrap();
        let budget = crate::blocking_wait::ReplyBudget::with_deadline(
            std::time::Instant::now() - std::time::Duration::from_millis(750),
            std::time::Instant::now() + std::time::Duration::from_secs(10),
        );
        let wait = WatchWait::new(old.clone(), watch, budget, 3000);
        let key = ledger::Key {
            carrier: "broca".into(),
            call_key: "held-watch".into(),
        };
        let scope = ledger::ScopeIdentity {
            owner: "core".into(),
            scope_ref: "worker".into(),
            scope_epoch: 1,
        };
        let mut held = json!({"content":[{"type":"text","text":""}],"held":{"reason":"running","yielded":true},"_aft_restart_watch":wait.checkpoint(),"_aft_watch_incarnation":"old-process","_aft_include_structured":true});
        {
            let db = old.db().unwrap();
            let conn = db.lock().unwrap();
            ledger::admit(
                &conn,
                &key,
                "digest",
                Some(&scope),
                ledger::State::DispatchStarted,
            )
            .unwrap();
            ledger::hold_watch(&conn, &key, &serde_json::to_vec(&held).unwrap()).unwrap();
        }
        old.bash_background().detach();
        drop(wait);
        drop(old);
        let restarted = recovery_context(&root, &storage);
        ledger::recover(&restarted.db().unwrap().lock().unwrap()).unwrap();
        assert_eq!(
            ledger::get(&restarted.db().unwrap().lock().unwrap(), &key)
                .unwrap()
                .unwrap()
                .state,
            ledger::State::DispatchStarted
        );
        recover_watches(restarted.clone(), &WatchYields::default()).unwrap();
        std::fs::write(release, "").unwrap();
        let until = std::time::Instant::now() + std::time::Duration::from_secs(10);
        let result = loop {
            let row = ledger::get(&restarted.db().unwrap().lock().unwrap(), &key)
                .unwrap()
                .unwrap();
            if row.state == ledger::State::Settled {
                break serde_json::from_slice::<Value>(&row.frame.unwrap().body).unwrap();
            }
            assert!(
                std::time::Instant::now() < until,
                "recovered watch did not settle"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        };
        assert_ne!(result["isError"], true, "{result}");
        assert!(
            result["content"].to_string().contains("restart-released"),
            "{result}"
        );
        assert!(
            result["structuredContent"]["waited"]["elapsed_ms"]
                .as_u64()
                .unwrap()
                >= 750,
            "{result}"
        );
        assert_eq!(result["structuredContent"]["waited"]["limit_ms"], 3000);
        let unknown = ledger::Key {
            carrier: "broca".into(),
            call_key: "expired-watch".into(),
        };
        held["_aft_restart_watch"]["started_ms"] = json!(ledger::now_ms() - 6000);
        {
            let db = restarted.db().unwrap();
            let conn = db.lock().unwrap();
            ledger::admit(
                &conn,
                &unknown,
                "other",
                Some(&scope),
                ledger::State::DispatchStarted,
            )
            .unwrap();
            ledger::hold_watch(&conn, &unknown, &serde_json::to_vec(&held).unwrap()).unwrap();
        }
        recover_watches(restarted.clone(), &WatchYields::default()).unwrap();
        let row = ledger::get(&restarted.db().unwrap().lock().unwrap(), &unknown)
            .unwrap()
            .unwrap();
        assert_eq!(row.state, ledger::State::Settled);
        assert_eq!(row.frame.unwrap().body, ledger::unknown_held_result().body);
    }

    #[test]
    fn runner_restart_refuses_calls_that_have_not_reached_their_wait() {
        let route = super::super::route_key(1, 1);
        let calls = super::super::drain::HeldBashCalls::default();
        let _claim = calls.insert(route, 7);
        assert!(matches!(
            calls.claim_for_yield(route, 7, true),
            Err(NotYieldable::NotWaiting)
        ));
        let signal = crate::commands::bash_watch::YieldSignal::default();
        assert!(!watch_can_hold(&signal));
        assert!(!watch_is_held(&signal));
    }

    /// The role crate's shared `call-yield.json` vectors: every request the
    /// contract lists is accepted or refused naming the same field.
    #[test]
    fn requests_follow_the_shared_vectors() {
        let vectors: Value =
            serde_json::from_str(cortexkit_role_tool_provider::vectors::CALL_YIELD_JSON).unwrap();
        let requests = vectors["requests"].as_array().unwrap();
        assert!(!requests.is_empty());
        for case in requests {
            let parsed = parse_request(&case["request"]);
            if case["valid"] == true {
                let parsed = parsed.unwrap_or_else(|error| panic!("{case}: {error:?}"));
                assert_eq!(parsed.call_key, case["request"]["arguments"]["call_key"]);
                assert_eq!(parsed.reason, case["request"]["arguments"]["reason"]);
            } else {
                let error = parsed.unwrap_err();
                assert_eq!(error.code, "invalid_request", "{case}");
                assert_eq!(error.detail.unwrap()["field"], case["field"], "{case}");
            }
        }
        // A body that is not a request at all is refused naming `arguments`.
        let error = parse_request(&json!({"name": "tool.yield"})).unwrap_err();
        assert_eq!(error.detail.unwrap()["field"], "arguments");
    }

    #[test]
    fn answers_have_the_contract_shapes() {
        assert_eq!(YieldAnswer::Accepted.body(), json!({"answer": "accepted"}));
        assert_eq!(
            YieldAnswer::UnknownCall.body(),
            json!({"answer": "unknown_call"})
        );
        assert_eq!(
            YieldAnswer::NotYieldable(NotYieldable::Tool).body(),
            json!({"answer": "not_yieldable", "reason": "tool_not_yieldable"})
        );
    }

    #[test]
    fn opting_in_needs_all_three_consumer_capabilities() {
        let caps = |list: &[&str]| list.iter().map(|cap| cap.to_string()).collect::<Vec<_>>();
        assert!(consumer_reads_call_yield(Some(&caps(&[
            "tool-result/v1",
            "held-reply/v1",
            "call-yield/v1"
        ]))));
        for missing in [
            caps(&["held-reply/v1", "call-yield/v1"]),
            caps(&["tool-result/v1", "call-yield/v1"]),
            caps(&["tool-result/v1", "held-reply/v1"]),
        ] {
            assert!(!consumer_reads_call_yield(Some(&missing)), "{missing:?}");
        }
        assert!(!consumer_reads_call_yield(None));
    }

    #[test]
    fn a_watch_is_asked_once_and_only_while_it_waits() {
        let yields = WatchYields::default();
        let route = super::super::route_key(1, 1);
        let signal = yields.register(route, 7, None);
        assert!(!yields.request(route, 8), "no watch answers corr 8");
        assert!(yields.request(route, 7));
        assert!(crate::tools_test_support::watch_yield_requested(&signal));
        assert!(!yields.request(route, 7), "a watch is asked only once");
        drop(signal);
        let _other = yields.register(route, 9, None);
        assert!(!yields.request(route, 7), "an ended watch is not waiting");
        // Its reply, which is not sent yet, still keeps this one's signal.
        let ended = yields.register(route, 11, None);
        ended.mark_finished();
        assert!(!yields.request(route, 11), "an ended watch is not waiting");
    }

    /// An attempt to save a hold can fail after it moved the watch.
    #[test]
    fn retried_hold_finds_the_watch_it_already_moved() {
        let fixture = LiveHeldWatch::new();
        let take = |signal| {
            let (route, key) = (fixture.route, &fixture.key);
            fixture.watches.move_to_held(route, 9, key, signal)
        };
        assert!(take(&fixture.signal));
        assert!(take(&fixture.signal));
        assert!(!take(&Arc::default()), "another watch of the same call");
    }

    /// The hold of a watch without a route is saved again after a failure. By
    /// then the call can have its final answer and its key name a later call.
    #[test]
    fn retried_hold_spares_a_later_call_that_reused_the_key() {
        let fixture = LiveHeldWatch::new();
        let hold = |expected| {
            save_hold(
                &fixture.signal,
                fixture.key.clone(),
                true,
                br#"{"held":{"reason":"running","yielded":true}}"#,
                expected,
                |_| true,
            )
        };
        crate::commands::bash_watch::restart::watch_route_ended(&fixture.signal);
        let writer = block_ledger_writes(&fixture.ctx, &fixture._dir.path().join("storage"));
        let SavedHold::Retry { row: Some(row), .. } = hold(None) else {
            panic!("the write is blocked and the row can be read");
        };
        drop(writer);
        reuse_key(&fixture.ctx, &fixture.key);
        assert!(matches!(
            hold(Some(row)),
            SavedHold::Done { owns_reply: false }
        ));
        let db = fixture.ctx.db().unwrap();
        let row = ledger::get(&db.lock().unwrap(), &fixture.key).unwrap();
        assert!(row.unwrap().frame.is_none(), "the later call is not held");
    }

    /// Two projects sharing one ledger, and a watch the first one held before a restart.
    struct SavedWatch {
        _dir: tempfile::TempDir,
        root: std::path::PathBuf,
        other: std::path::PathBuf,
        storage: std::path::PathBuf,
        key: ledger::Key,
        owner: SessionKey,
        expires_at: i64,
    }

    impl SavedWatch {
        /// `command` runs in the background until it ends on its own.
        /// `watch_ms` is the watch's own limit. An `old_checkpoint` was written
        /// before AFT saved the watch's project root.
        fn new(command: Option<&str>, watch_ms: u64, old_checkpoint: bool) -> Self {
            crate::subc::lower_hooks::register();
            let dir = tempfile::tempdir().unwrap();
            let storage = dir.path().join("storage");
            let root = dir.path().join("project");
            let other = dir.path().join("other-project");
            std::fs::create_dir_all(&root).unwrap();
            std::fs::create_dir_all(&other).unwrap();
            let owner = SessionKey::new("direct", "runner", "held");
            let old = recovery_context(&root, &storage);
            let task = command.map_or_else(
                || "bash-absent".to_owned(),
                |command| {
                    let launch = serde_json::from_value(json!({"id":"launch", "command":"bash", "session_id":"held", "params":{"command":command,"background":true,"timeout":30000}})).unwrap();
                    let launched = crate::commands::bash::handle(&launch, &old);
                    assert!(launched.success, "{launched:?}");
                    launched.data["task_id"].as_str().unwrap().to_owned()
                },
            );
            let principal = crate::sandbox_spawn::AuthenticatedPrincipal::RouteBind {
                trust: crate::sandbox_spawn::PrincipalTrust::FirstParty,
                route_channel: 8,
                route_epoch: 1,
                project_root: root.clone(),
                harness: owner.harness.clone(),
                session_id: owner.session.clone(),
                principal_id: Some(owner.principal.clone()),
            };
            let request = serde_json::from_value(json!({"id":"watch", "command":"bash_watch", "session_id":"held", "task_id":task, "timeout_ms":watch_ms})).unwrap();
            let mut checkpoint =
                crate::sandbox_spawn::with_authenticated_principal(principal, || {
                    WatchWait::new(
                        old.clone(),
                        request,
                        crate::blocking_wait::ReplyBudget::with_deadline(
                            Instant::now(),
                            Instant::now() + Duration::from_millis(watch_ms + 5000),
                        ),
                        watch_ms,
                    )
                    .checkpoint()
                });
            if old_checkpoint {
                checkpoint.as_object_mut().unwrap().remove("project_root");
            }
            let expires_at = checkpoint["started_ms"].as_i64().unwrap() + watch_ms as i64;
            let held = json!({"content":[{"type":"text","text":""}],"held":{"reason":"running","yielded":true},"_aft_restart_watch":checkpoint,"_aft_watch_incarnation":"old-process","_aft_include_structured":true});
            let key = ledger::Key {
                carrier: "reserved:broca".into(),
                call_key: "held-watch".into(),
            };
            let scope = ledger::ScopeIdentity {
                owner: "core".into(),
                scope_ref: "held".into(),
                scope_epoch: 1,
            };
            {
                let db = old.db().unwrap();
                let conn = db.lock().unwrap();
                let state = ledger::State::DispatchStarted;
                ledger::admit(&conn, &key, "digest", Some(&scope), state).unwrap();
                ledger::hold_watch(&conn, &key, &serde_json::to_vec(&held).unwrap()).unwrap();
            }
            old.bash_background().detach();
            let saved = Self {
                _dir: dir,
                root,
                other,
                storage,
                key,
                owner,
                expires_at,
            };
            let conn = crate::db::open(&saved.storage.join("aft.db")).unwrap();
            ledger::recover(&conn).unwrap();
            saved
        }

        fn row(&self, ctx: &crate::context::AppContext) -> ledger::Row {
            let db = ctx.db().unwrap();
            let conn = db.lock().unwrap();
            ledger::get(&conn, &self.key).unwrap().unwrap()
        }

        async fn outcome(&self, ctx: &crate::context::AppContext) -> (String, Value) {
            tokio::time::timeout(Duration::from_secs(25), async {
                loop {
                    let row = self.row(ctx);
                    if row.state == ledger::State::Settled {
                        let body = serde_json::from_slice(&row.frame.unwrap().body).unwrap();
                        break (row.outcome.unwrap(), body);
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .expect("the held watch settles")
        }
    }

    /// Another process's write lock on the ledger. AFT's own connection gives up
    /// on it at once, instead of after SQLite's usual five seconds.
    fn block_ledger_writes(
        ctx: &crate::context::AppContext,
        storage: &std::path::Path,
    ) -> rusqlite::Connection {
        let db = ctx.db().unwrap();
        db.lock().unwrap().busy_timeout(Duration::ZERO).unwrap();
        let other = rusqlite::Connection::open(storage.join("aft.db")).unwrap();
        other.execute_batch("BEGIN IMMEDIATE").unwrap();
        other
    }

    #[tokio::test]
    async fn abandoned_watch_settles_after_the_database_was_busy_at_its_expiry() {
        let saved = SavedWatch::new(None, 1500, false);
        let other = recovery_context(&saved.other, &saved.storage);
        let metrics = Arc::new(super::super::DispatchPathMetrics::new());
        schedule_recovery(other.clone(), metrics.clone());
        let waiting = &metrics.watch_yields.settling_abandoned;
        tokio::time::timeout(Duration::from_secs(20), async {
            while !waiting.load(std::sync::atomic::Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the watch is left until it expires");
        let writer = block_ledger_writes(&other, &saved.storage);
        let expiry = u64::try_from(saved.expires_at - ledger::now_ms()).unwrap_or(0);
        tokio::time::sleep(Duration::from_millis(expiry + 500)).await;
        assert_eq!(saved.row(&other).state, ledger::State::DispatchStarted);
        drop(writer);
        assert_eq!(saved.outcome(&other).await.0, "outcome_unknown");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_watch_resumes_after_the_database_was_busy_at_the_restart() {
        let saved = SavedWatch::new(Some("sleep 3"), 20_000, false);
        let own = recovery_context(&saved.root, &saved.storage);
        let writer = block_ledger_writes(&own, &saved.storage);
        schedule_recovery(
            own.clone(),
            Arc::new(super::super::DispatchPathMetrics::new()),
        );
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(writer);
        let (outcome, body) = saved.outcome(&own).await;
        assert_eq!(outcome, "ok", "{body}");
    }

    #[cfg(unix)]
    async fn recover_with_other_project_first(old_checkpoint: bool) {
        let saved = SavedWatch::new(Some("sleep 2"), 20_000, old_checkpoint);
        let watches = WatchYields::default();
        let other = recovery_context(&saved.other, &saved.storage);
        let expiry_ms = recover_watches(other.clone(), &watches)
            .unwrap()
            .expect("the watch is left");
        assert!(expiry_ms > ledger::now_ms());
        assert_eq!(saved.row(&other).state, ledger::State::DispatchStarted);

        let owner = recovery_context(&saved.root, &saved.storage);
        assert_eq!(recover_watches(owner.clone(), &watches).unwrap(), None);
        // A later pass of the other project must not touch the claimed watch.
        assert_eq!(recover_watches(other, &watches).unwrap(), None);
        let (outcome, body) = saved.outcome(&owner).await;
        assert_eq!(outcome, "ok", "{body}");
        assert!(
            body["content"].to_string().contains("completed (exit 0)"),
            "{body}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_watch_resumes_in_its_own_project_when_another_comes_back_first() {
        recover_with_other_project_first(false).await;
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn held_watch_saved_without_its_root_resumes_in_its_callers_project() {
        recover_with_other_project_first(true).await;
    }

    #[tokio::test]
    async fn another_project_settles_a_held_watch_that_expired_during_the_restart() {
        let saved = SavedWatch::new(None, 1, false);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let other = recovery_context(&saved.other, &saved.storage);
        assert_eq!(
            recover_watches(other.clone(), &WatchYields::default()).unwrap(),
            None
        );
        let row = saved.row(&other);
        assert_eq!(row.state, ledger::State::Settled);
        assert_eq!(row.outcome.as_deref(), Some("outcome_unknown"));
    }

    #[tokio::test]
    async fn held_watch_of_a_project_that_never_comes_back_settles_when_it_expires() {
        let saved = SavedWatch::new(None, 3000, false);
        let other = recovery_context(&saved.other, &saved.storage);
        schedule_recovery(
            other.clone(),
            Arc::new(super::super::DispatchPathMetrics::new()),
        );
        let (outcome, _) = saved.outcome(&other).await;
        assert_eq!(outcome, "outcome_unknown");
        let settled_at = saved.row(&other).settled_at.unwrap();
        assert!(settled_at >= saved.expires_at, "settled before it expired");
    }

    #[tokio::test]
    async fn expired_watch_cleanup_spares_a_later_call_that_reused_the_key() {
        let saved = SavedWatch::new(None, 1, false);
        tokio::time::sleep(Duration::from_millis(5)).await;
        let other = recovery_context(&saved.other, &saved.storage);
        let db = other.db().unwrap();
        let found = SavedWatches::scan(&db, Some(&saved.other)).unwrap();
        assert_eq!(found.expired.len(), 1);
        reuse_key(&other, &saved.key);
        found.settle_expired(&db).unwrap();
        assert_later_call_runs(&other, &saved.key);
    }

    #[tokio::test]
    async fn recovery_of_a_stopped_watch_spares_a_later_call_that_reused_the_key() {
        let saved = SavedWatch::new(None, 20_000, false);
        let watches = WatchYields::default();
        watches.stop_session(&saved.owner);
        let own = recovery_context(&saved.root, &saved.storage);
        let fenced = std::cell::Cell::new(false);
        recover_watches_with_fence_observer(own.clone(), &watches, |_| {
            fenced.set(true);
            reuse_key(&own, &saved.key);
        })
        .unwrap();
        assert!(fenced.get(), "the stop blocked the watch from resuming");
        assert_later_call_runs(&own, &saved.key);
    }

    #[tokio::test]
    async fn stop_session_spares_a_later_call_that_reused_a_held_watchs_key() {
        let saved = SavedWatch::new(None, 20_000, false);
        let other = recovery_context(&saved.other, &saved.storage);
        let executor = crate::context::Executor::new();
        let other_root = crate::path_identity::ProjectRootId::from_path(&saved.other).unwrap();
        assert!(executor.register_actor(other_root, other.clone()));
        let mut reported = Vec::new();
        observe_unregistered_watch_stops(
            &saved.storage.join("aft.db"),
            &saved.owner,
            &HashSet::new(),
            true,
            Instant::now() + Duration::from_secs(10),
            |watches| {
                reuse_key(&other, &saved.key);
                cancel_stopped_watches(&executor, watches);
            },
            |_, stop| reported.push(stop),
        )
        .unwrap();
        assert_later_call_runs(&other, &saved.key);
        assert!(
            matches!(
                reported[..],
                [RecordedWatchStop::Found, RecordedWatchStop::AlreadyFinished]
            ),
            "the watch is over; the later call's state is not the watch's"
        );
    }

    #[tokio::test]
    async fn stop_session_cancels_a_held_watch_whose_project_has_not_come_back() {
        let saved = SavedWatch::new(None, 20_000, false);
        let watches = WatchYields::default();
        let other = recovery_context(&saved.other, &saved.storage);
        assert!(recover_watches(other.clone(), &watches).unwrap().is_some());
        let (_, registered, owns_fence) = watches.stop_session_with_registered(&saved.owner);
        assert!(registered.is_empty() && owns_fence);
        let executor = crate::context::Executor::new();
        let other_root = crate::path_identity::ProjectRootId::from_path(&saved.other).unwrap();
        assert!(executor.register_actor(other_root, other.clone()));
        let database = saved.storage.join("aft.db");
        let owner = saved.owner.clone();
        let reported = tokio::task::spawn_blocking(move || {
            let mut reported = Vec::new();
            observe_unregistered_watch_stops(
                &database,
                &owner,
                &registered,
                owns_fence,
                Instant::now() + Duration::from_secs(10),
                |keys| cancel_stopped_watches(&executor, keys),
                |_, stop| reported.push(stop),
            )
            .unwrap();
            reported
        })
        .await
        .unwrap();
        assert!(matches!(
            reported[..],
            [RecordedWatchStop::Found, RecordedWatchStop::Stopped]
        ));
        assert_eq!(saved.outcome(&other).await.0, "cancelled");
        // The project coming back later must not revive the stopped watch.
        let own = recovery_context(&saved.root, &saved.storage);
        assert_eq!(recover_watches(own, &watches).unwrap(), None);
        assert!(watches.held(&saved.key).is_none());
    }

    #[cfg(test)]
    #[cfg(not(windows))]
    use aft_engine::test_bridge::bash_remote::BgTaskRegistryTestExt as _;
}

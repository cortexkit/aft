//! Watch restart state belongs to the waiting tool, not its delivery route.
use serde_json::Value;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use crate::commands::bash_watch::YieldSignal;
use crate::db::call_ledger as ledger;
use crate::protocol::Response;

/// The ledger row of a held watch. A held watch is settled by its row, never
/// by its key alone: something else can settle it while its wait still runs.
/// During a module swap, for example, the new AFT process resumes the watch
/// while the old one still waits for it. Once that result is acknowledged, the
/// row is deleted and a later call may use the key.
#[derive(Clone)]
pub struct WatchRow {
    pub key: ledger::Key,
    pub event_id: String,
}

impl WatchRow {
    /// Settles this watch. False when it was settled before, whether or not
    /// its key names a later call by now.
    pub fn settle(
        &self,
        conn: &rusqlite::Connection,
        result: &ledger::RecordedFrame,
        outcome: &str,
        source: Option<&[u8]>,
    ) -> rusqlite::Result<bool> {
        let now = ledger::now_ms();
        ledger::settle_event(
            conn,
            &self.key,
            &self.event_id,
            result,
            outcome,
            now,
            source,
        )
    }

    pub fn settle_unknown(&self, conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
        self.settle(
            conn,
            &ledger::unknown_held_result(),
            "outcome_unknown",
            None,
        )
    }

    pub fn settle_cancelled(&self, conn: &rusqlite::Connection) -> rusqlite::Result<bool> {
        let error = subc_protocol::ErrorBody::new("cancelled", "request cancelled");
        let frame = ledger::RecordedFrame {
            ty: subc_protocol::FrameType::Error,
            body: serde_json::to_vec(&error).expect("cancel error serializes"),
        };
        self.settle(conn, &frame, "cancelled", None)
    }
}

/// Whether a watch is reserved for a hold, and whether its route has ended.
/// Whichever of the two comes first decides who answers the call, so both are
/// in one atomic. It is apart from the restart lock because the daemon's frame
/// loop reads it when a route closes, and a thread keeps that lock while it
/// writes to the database.
#[derive(Default)]
pub(super) struct RouteHold(AtomicU8);

const RESERVED: u8 = 1;
const ROUTE_ENDED: u8 = 2;

impl RouteHold {
    /// Refused once the route has ended: the watch was then already asked to
    /// end and answer.
    fn reserve(&self) -> bool {
        self.0
            .compare_exchange(0, RESERVED, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    /// False when the route ended while the hold was reserved.
    fn clear(&self) -> bool {
        self.0
            .compare_exchange(RESERVED, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
    }

    fn reserved(&self) -> bool {
        self.0.load(Ordering::SeqCst) & RESERVED != 0
    }
}

/// Records that the route of the watch's call has ended. True when the watch
/// is held or reserved for a hold: it keeps waiting, and its result goes to the
/// call's ledger row. False when it still owes its reply; it can't be held
/// from now on. Takes no lock.
pub fn watch_route_ended(signal: &YieldSignal) -> bool {
    signal.route.0.fetch_or(ROUTE_ENDED, Ordering::SeqCst) & RESERVED != 0
}

/// A watch owns its wait independently of the route after a restart yield.
/// The mutex also orders a racing completion against writing the held wait to the ledger.
#[derive(Default)]
pub(super) struct WatchRestart {
    wait: Option<WatchWait>,
    held: Option<(WatchRow, bool)>,
    finished: bool,
    unknown: bool,
    response: Option<Response>,
    resume: Option<(crate::commands::blocking_wait::ReplyBudget, u64)>,
    release: Option<ReleaseWatch>,
    release_observed: bool,
}

type ReleaseWatch = Box<dyn FnOnce(&WatchWait, &ledger::Key, bool, &Response) -> bool + Send>;

/// Wake a durably held watch. Its existing reply builder supplies the
/// current-state result; the callback commits it or loses to settlement.
pub fn request_watch_release(signal: &YieldSignal, release: ReleaseWatch) -> bool {
    let mut state = signal.restart.lock().unwrap();
    if state.finished || state.held.is_none() || state.release.is_some() || !signal.request() {
        return false;
    }
    state.release = Some(release);
    true
}

pub(super) fn observe_watch_release(signal: &YieldSignal) {
    let mut state = signal.restart.lock().unwrap();
    state.release_observed = state.release.is_some();
}

/// Whether the wait just ended for a pending release rather than on its own.
pub(super) fn release_observed(signal: &YieldSignal) -> bool {
    signal.restart.lock().unwrap().release_observed
}

/// Offer the watch's current-state reply to the pending release. True when
/// the release committed it, which ends the watch. False when the release
/// failed or lost to another outcome: the watch is left exactly as it was and
/// keeps waiting, with nothing settled.
pub(super) fn offer_release(signal: &YieldSignal, response: &Response) -> bool {
    let mut state = signal.restart.lock().unwrap();
    state.release_observed = false;
    let release = state.release.take();
    let released = match (release, &state.held, &state.wait) {
        (Some(release), Some((row, structured)), Some(wait)) if !state.finished => {
            release(wait, &row.key, *structured, response)
        }
        _ => false,
    };
    if released {
        state.finished = true;
        state.held = None;
        state.wait = None;
    } else {
        signal
            .requested
            .store(false, std::sync::atomic::Ordering::SeqCst);
    }
    released
}

/// The original request, principal and timing of a watch that can survive a restart.
#[derive(Clone)]
pub struct WatchWait {
    ctx: Arc<crate::context::AppContext>,
    request: crate::protocol::RawRequest,
    budget: crate::commands::blocking_wait::ReplyBudget,
    limit_ms: u64,
    principal: crate::sandbox_spawn::AuthenticatedPrincipal,
    observation_only: bool,
}

impl WatchWait {
    /// Capture the current principal along with the request's wait budget.
    pub fn new(
        ctx: Arc<crate::context::AppContext>,
        request: crate::protocol::RawRequest,
        budget: crate::commands::blocking_wait::ReplyBudget,
        limit_ms: u64,
    ) -> Self {
        Self {
            ctx,
            request,
            budget,
            limit_ms,
            principal: crate::sandbox_spawn::current_authenticated_principal(),
            observation_only: false,
        }
    }

    pub fn with_observation_only(mut self, observation_only: bool) -> Self {
        self.observation_only = observation_only;
        self
    }

    /// Copy the context handle used by the original watch.
    pub fn ctx(&self) -> Arc<crate::context::AppContext> {
        self.ctx.clone()
    }

    /// Copy the request as it was when the watch started.
    pub fn request(&self) -> crate::protocol::RawRequest {
        self.request.clone()
    }

    /// Encode the original wait and its deadline for restart recovery.
    pub fn checkpoint(&self) -> Value {
        let now = std::time::Instant::now();
        let wall = crate::db::call_ledger::now_ms();
        serde_json::json!({
            "id": self.request.id, "params": self.request.params,
            "session": self.request.session_id,
            "started_ms": wall - now.saturating_duration_since(self.budget.received_at).as_millis() as i64,
            "deadline_ms": wall + self.budget.deadline.saturating_duration_since(now).as_millis() as i64,
            "limit_ms": self.limit_ms,
            "principal": self.principal,
            "observation_only": self.observation_only,
            "worker_limit_ms": crate::commands::bash_orchestrate::worker_wait_max_ms(&self.ctx),
            "primary_cap_ms": self.ctx.config().bash.watch_sync_max_ms,
            "project_root": self.ctx.config().project_root.as_deref().map(canonical_root),
        })
    }
}

/// The project whose task registry the saved wait used. Only that project can
/// find the task again: a registry refuses tasks recorded for another project.
/// Checkpoints written before the root was saved name only the caller's folder.
pub fn saved_project_root(saved: &Value) -> Option<std::path::PathBuf> {
    saved["project_root"]
        .as_str()
        .map(std::path::PathBuf::from)
        .or_else(|| {
            saved["principal"]["RouteBind"]["project_root"]
                .as_str()
                .map(|root| canonical_root(root.as_ref()))
        })
}

/// The spelling both sides of the project comparison use. A folder that no
/// longer exists keeps its saved spelling.
pub fn canonical_root(root: &std::path::Path) -> std::path::PathBuf {
    crate::path_identity::ProjectRootId::from_path(root)
        .map_or_else(|_| root.to_owned(), |root| root.into_path_buf())
}

pub(crate) fn watch_resume_timing(
    signal: &crate::commands::bash_watch::YieldSignal,
) -> Option<(crate::commands::blocking_wait::ReplyBudget, u64)> {
    signal.restart.lock().unwrap().resume
}

pub(crate) fn watch_waiting(signal: &crate::commands::bash_watch::YieldSignal, wait: WatchWait) {
    signal.restart.lock().unwrap().wait = Some(wait);
}

/// Reserve a waiting watch for handoff; takes only the restart lock.
pub fn reserve_watch_hold(signal: &YieldSignal) -> bool {
    let state = signal.restart.lock().unwrap();
    state.wait.is_some() && !state.finished && signal.route.reserve()
}

/// Release the reservation after a failed persistence attempt; takes only the
/// restart lock. False when the route has ended meanwhile: the watch then stays
/// reserved, because its reply can no longer be delivered and only the ledger
/// row can carry its result. The caller must persist the hold again.
pub fn clear_watch_hold(signal: &YieldSignal) -> bool {
    let _state = signal.restart.lock().unwrap();
    signal.route.clear()
}

/// The ledger row of a waiting watch's call, or `None` once the call has its
/// final answer. Takes the restart lock, then the call-ledger lock.
pub fn running_watch_row(
    signal: &YieldSignal,
    key: &ledger::Key,
) -> Result<Option<WatchRow>, String> {
    let state = signal.restart.lock().unwrap();
    let wait = state.wait.as_ref().ok_or("watch is no longer waiting")?;
    let db = wait.ctx.db().ok_or("Call ledger is unavailable")?;
    let conn = db.lock().map_err(|e| e.to_string())?;
    let row = ledger::get(&conn, key).map_err(|e| e.to_string())?;
    Ok(row
        .filter(|row| row.state == ledger::State::DispatchStarted)
        .map(|row| WatchRow {
            key: row.key,
            event_id: row.event_id,
        }))
}

/// Restore the reservation and original timing together; takes only the restart lock.
pub fn recover_watch_hold(signal: &YieldSignal, row: WatchRow, structured: bool, wait: WatchWait) {
    let mut state = signal.restart.lock().unwrap();
    signal.route.reserve();
    state.held = Some((row, structured));
    state.resume = Some((wait.budget, wait.limit_ms));
    state.wait = Some(wait);
}

/// Persist a reserved watch, or settle it if the response won the race.
/// Takes the restart lock first, then the call-ledger lock. The settlement
/// callback runs under the restart lock, with the call-ledger lock released.
/// A refused ownership transfer settles the hold as cancelled without
/// sending a held reply: the stop path already owns the original reply.
pub fn persist_watch_hold(
    signal: &YieldSignal,
    key: ledger::Key,
    structured: bool,
    retained: &[u8],
    claim_reply: impl FnOnce(&ledger::Key) -> bool,
    settle: impl FnOnce(&WatchWait, &WatchRow, bool, Response),
) -> Result<bool, String> {
    let mut state = signal.restart.lock().unwrap();
    let wait = state.wait.as_ref().ok_or("watch is no longer waiting")?;
    let db = wait.ctx.db().ok_or("Call ledger is unavailable")?;
    let mut body: Value = serde_json::from_slice(retained).map_err(|e| e.to_string())?;
    body["_aft_restart_watch"] = wait.checkpoint();
    body["_aft_watch_incarnation"] = serde_json::json!(ledger::provider_incarnation());
    body["_aft_include_structured"] = serde_json::json!(structured);
    let row = {
        let conn = db.lock().map_err(|e| e.to_string())?;
        hold_row(&conn, key, &body.to_string().into_bytes()).map_err(|e| e.to_string())?
    };
    if !claim_reply(&row.key) {
        let conn = db.lock().map_err(|e| e.to_string())?;
        row.settle_cancelled(&conn).map_err(|e| e.to_string())?;
        return Ok(false);
    }
    if state.unknown {
        let conn = db.lock().map_err(|e| e.to_string())?;
        row.settle_unknown(&conn).map_err(|e| e.to_string())?;
    } else if let Some(response) = state.response.take() {
        let wait = state.wait.take().unwrap();
        settle(&wait, &row, structured, response);
    } else {
        state.held = Some((row, structured));
    }
    Ok(true)
}

/// Writes the hold and reads which row it is on, in one transaction.
fn hold_row(
    conn: &rusqlite::Connection,
    key: ledger::Key,
    body: &[u8],
) -> rusqlite::Result<WatchRow> {
    let tx = rusqlite::Transaction::new_unchecked(conn, rusqlite::TransactionBehavior::Immediate)?;
    ledger::hold_watch(&tx, &key, body)?;
    let row = ledger::get(&tx, &key)?.ok_or(rusqlite::Error::QueryReturnedNoRows)?;
    tx.commit()?;
    Ok(WatchRow {
        key,
        event_id: row.event_id,
    })
}

/// Report whether the restart path reserved the watch; takes no lock.
pub fn watch_is_held(signal: &crate::commands::bash_watch::YieldSignal) -> bool {
    signal.route.reserved()
}

/// Publish the terminal reply, settling it immediately if the hold is already durable.
/// Takes the restart lock before any call-ledger lock.
pub fn watch_finished(
    signal: &crate::commands::bash_watch::YieldSignal,
    response: &crate::protocol::Response,
) -> bool {
    let mut state = signal.restart.lock().unwrap();
    state.finished = true;
    if !signal.route.reserved() {
        return false;
    }
    state.unknown |= state.resume.is_some() && !response.success;
    if let Some((row, structured)) = state.held.take() {
        if let Some(wait) = state.wait.take() {
            if state.unknown {
                if let Some(db) = wait.ctx.db() {
                    if let Ok(conn) = db.lock() {
                        let _ = row.settle_unknown(&conn);
                    }
                }
            } else {
                // A release still pending here lost to the watch's own end;
                // dropping it below answers that the watch is no longer waiting.
                settle_watch(&wait, &row, structured, copy_watch_response(response));
            }
        }
    } else {
        state.response = Some(copy_watch_response(response));
    }
    state.release = None;
    true
}

/// Copy a terminal watch reply, including any undelivered notices.
pub fn copy_watch_response(response: &crate::protocol::Response) -> crate::protocol::Response {
    crate::protocol::Response {
        id: response.id.clone(),
        success: response.success,
        data: response.data.clone(),
        notices: response.notices.clone(),
    }
}

/// Mark recovery as unknown; takes the restart lock before any call-ledger lock.
pub fn watch_unknown(signal: &crate::commands::bash_watch::YieldSignal) {
    let mut state = signal.restart.lock().unwrap();
    state.finished = true;
    state.unknown = true;
    state.release = None;
    if state.held.is_some() {
        if let (Some((row, _)), Some(wait)) = (state.held.take(), state.wait.take()) {
            if let Some(db) = wait.ctx.db() {
                if let Ok(conn) = db.lock() {
                    let _ = row.settle_unknown(&conn);
                }
            }
        }
    }
}

type SettleWatch = fn(&WatchWait, &WatchRow, bool, crate::protocol::Response);
static SETTLE_WATCH: OnceLock<SettleWatch> = OnceLock::new();
/// Register the callback that settles completed restart-held watches.
pub fn register(settle: SettleWatch) {
    let _ = SETTLE_WATCH.set(settle);
}
#[cfg(any(test, feature = "test-support"))]
pub(crate) fn registered() -> bool {
    SETTLE_WATCH.get().is_some()
}
fn settle_watch(
    wait: &WatchWait,
    row: &WatchRow,
    structured: bool,
    response: crate::protocol::Response,
) {
    if let Some(settle) = SETTLE_WATCH.get() {
        settle(wait, row, structured, response);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watch_completion_between_reservation_and_persistence_is_settled_once() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        ));
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        ctx.set_db(db.clone());
        let key = ledger::Key {
            carrier: "test".into(),
            call_key: "watch".into(),
        };
        ledger::admit(
            &db.lock().unwrap(),
            &key,
            "digest",
            None,
            ledger::State::DispatchStarted,
        )
        .unwrap();

        let signal = YieldSignal::default();
        let request = serde_json::from_value(serde_json::json!({
            "id": "watch", "command": "bash_watch", "task_id": "test-task"
        }))
        .unwrap();
        watch_waiting(
            &signal,
            WatchWait::new(
                ctx,
                request,
                crate::blocking_wait::ReplyBudget::new(std::time::Instant::now(), None),
                3000,
            ),
        );
        assert!(reserve_watch_hold(&signal));
        assert!(watch_finished(
            &signal,
            &Response::success(
                "watch",
                serde_json::json!({
                    "status": "completed", "output": "finished while the hold was reserved"
                })
            )
        ));

        let mut settlement = None;
        persist_watch_hold(
            &signal,
            key.clone(),
            true,
            br#"{"held":{"yielded":true}}"#,
            |_| true,
            |wait, settled, structured, response| {
                assert_eq!(settled.key, key);
                assert!(structured);
                assert_eq!(wait.request().id, "watch");
                assert!(
                    db.try_lock().is_ok(),
                    "settlement must not inherit the ledger lock"
                );
                settlement = Some(response);
            },
        )
        .unwrap();
        let response = settlement.expect("the racing terminal reply must reach settlement");
        assert_eq!(
            response.data["output"],
            "finished while the hold was reserved"
        );
        assert!(persist_watch_hold(
            &signal,
            key,
            true,
            b"{}",
            |_| true,
            |_, _, _, _| {
                panic!("the terminal reply was consumed by the first settlement");
            }
        )
        .is_err());
    }

    /// A held watch whose release does not commit keeps waiting untouched:
    /// it is not stopped early and its interim state is not settled.
    #[test]
    fn failed_or_lost_watch_release_leaves_the_watch_waiting() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = Arc::new(crate::test_context(
            Box::new(crate::parser::TreeSitterProvider::new()),
            crate::config::Config::default(),
        ));
        let db = Arc::new(crate::db::DbMutex::new(
            crate::db::open(&dir.path().join("aft.db")).unwrap(),
        ));
        ctx.set_db(db.clone());
        let key = ledger::Key {
            carrier: "reserved:broca".into(),
            call_key: "held-watch".into(),
        };
        let scope = ledger::ScopeIdentity {
            owner: "reserved:core".into(),
            scope_ref: "scope".into(),
            scope_epoch: 1,
        };
        ledger::admit(
            &db.lock().unwrap(),
            &key,
            "digest",
            Some(&scope),
            ledger::State::DispatchStarted,
        )
        .unwrap();
        let signal = YieldSignal::default();
        let request = serde_json::from_value(serde_json::json!({
            "id": "held-watch", "command": "bash_watch", "task_id": "test-task"
        }))
        .unwrap();
        watch_waiting(
            &signal,
            WatchWait::new(
                ctx,
                request,
                crate::blocking_wait::ReplyBudget::new(std::time::Instant::now(), None),
                3000,
            ),
        );
        assert!(reserve_watch_hold(&signal));
        persist_watch_hold(
            &signal,
            key.clone(),
            true,
            br#"{"held":{"reason":"running","yielded":true}}"#,
            |_| true,
            |_, _, _, _| panic!("nothing finished before the hold"),
        )
        .unwrap();
        let interim = Response::success(
            "held-watch",
            serde_json::json!({"status": "running", "output": "interim"}),
        );
        let assert_still_waiting = |signal: &YieldSignal| {
            assert!(!signal.requested(), "the watch must not stop early");
            let state = signal.restart.lock().unwrap();
            assert!(state.held.is_some() && state.wait.is_some() && !state.finished);
            assert!(state.release.is_none() && !state.release_observed);
            drop(state);
            let row = ledger::get(&db.lock().unwrap(), &key).unwrap().unwrap();
            assert_eq!(
                row.state,
                ledger::State::DispatchStarted,
                "the interim state must not be settled"
            );
        };

        // The release cannot reach the database.
        assert!(request_watch_release(&signal, Box::new(|_, _, _, _| false)));
        observe_watch_release(&signal);
        assert!(release_observed(&signal));
        assert!(!offer_release(&signal, &interim));
        assert_still_waiting(&signal);

        // The release loses to a withdrawal stored first.
        ledger::withdraw(
            &db.lock().unwrap(),
            &key,
            Some(&scope),
            ledger::now_ms(),
            usize::MAX,
        )
        .unwrap();
        let release_db = db.clone();
        let release_scope = scope.clone();
        assert!(request_watch_release(
            &signal,
            Box::new(move |_, key, _, _| {
                ledger::release_held(
                    &release_db.lock().unwrap(),
                    key,
                    &release_scope,
                    &ledger::HeldReleaseTarget::Watch("test-task".into()),
                    &ledger::unknown_held_result(),
                    None,
                    |_| Ok(()),
                )
                .unwrap()
            })
        ));
        observe_watch_release(&signal);
        assert!(!offer_release(&signal, &interim));
        assert_still_waiting(&signal);

        // A release that commits ends the watch.
        assert!(request_watch_release(&signal, Box::new(|_, _, _, _| true)));
        observe_watch_release(&signal);
        assert!(offer_release(&signal, &interim));
        let state = signal.restart.lock().unwrap();
        assert!(state.finished && state.held.is_none() && state.wait.is_none());
    }
}

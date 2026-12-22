use super::super::persistence::{timing, DatabaseWaits};
use super::super::step_order::{KeyCheckResult, LedgerCall, Resume};
use super::super::{
    await_executor_response, route_key, DecodedFrame, DispatchPathMetrics, Executor, Lane,
    RouteIdentity,
};
use super::admission_close::Undispatched;
use super::LedgerEdge;
use crate::context::AppContext;
use crate::db::call_ledger::{self as ledger, Admission, State};
use crate::db::DbMutex;
use crate::protocol::Response;
use serde_json::json;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// An abandoned step-key probe that took at least this long is logged.
const SLOW_ABANDONED_PROBE: Duration = Duration::from_secs(1);

pub(super) type Admitted = (Admission, Option<Undispatched>);

#[derive(Default)]
pub(in crate::subc) struct LedgerPrerequisites<'a> {
    pub(in crate::subc) step_resume: Option<Resume>,
    pub(in crate::subc) database_waits: Option<&'a mut DatabaseWaits>,
}

impl LedgerPrerequisites<'_> {
    pub(super) fn ready_step(self) -> Option<Resume> {
        match self.step_resume {
            // A probe that ran during initialization never reached the ledger.
            // Once persistence is ready, check again before entering step order.
            Some(Resume::Replay(result)) if matches!(&*result, Err(error) if error.data["code"] == "database_initializing") => {
                Some(Resume::Retry)
            }
            resume => resume,
        }
    }

    pub(super) fn defer_open(
        &mut self,
        decoded: DecodedFrame,
        ctx: &Arc<AppContext>,
        name: &str,
        refusal: &Response,
    ) -> Result<(), DecodedFrame> {
        let Some(waits) = self
            .database_waits
            .as_deref_mut()
            .filter(|_| refusal.data["code"] == "database_initializing")
        else {
            return Err(decoded);
        };
        let route = route_key(decoded.frame.header.channel, decoded.frame.header.epoch);
        // A completed probe can name an existing execution. Keep that probe
        // with the frame so readiness cannot turn a replay into a new call.
        waits.defer_keyed_call(decoded, self.step_resume.take(), route, ctx, name)
    }
}

impl LedgerEdge {
    pub(super) fn check_step_key(
        &self,
        decoded: DecodedFrame,
        identity: &RouteIdentity,
        candidate: LedgerCall,
        executor: &Executor,
        metrics: &Arc<DispatchPathMetrics>,
        include_tool_result_body: bool,
    ) -> Result<(), DecodedFrame> {
        let id = format!(
            "step-key-{}-{}",
            decoded.frame.header.channel, decoded.frame.header.corr
        );
        let check = metrics
            .step_order
            .begin_key_check(decoded, identity, candidate.clone())?;
        let sweep_due = self.sweep_due(&identity.root, Instant::now());
        let (timing_tx, timing_rx) = tokio::sync::oneshot::channel();
        // Stored by the job itself: a session stop may already have queued the
        // next ledger job, which needs the result.
        let slot = check.slot();
        let request_id = id.clone();
        let root = identity.root.clone();
        let submitted = Instant::now();
        let rx = executor.submit_async(
            identity.root.clone(),
            Lane::CallLedger,
            id.clone(),
            Box::new(move |ctx| {
                let checked = timing::measure_queued(submitted, || {
                    run(
                        ctx,
                        &id,
                        candidate,
                        None,
                        include_tool_result_body,
                        sweep_due,
                    )
                    .map(|result| result.map(|(admission, _)| admission))
                });
                let timing = checked.1;
                *slot.lock().unwrap() = Some(checked);
                let _ = timing_tx.send(timing);
                Response::success(id, json!({}))
            }),
        );
        let metrics = metrics.clone();
        tokio::spawn(async move {
            let response = await_executor_response(rx, "ledger-admission".into()).await;
            let timing = timing_rx.await.unwrap_or_else(|_| {
                *check.slot().lock().unwrap() = Some((Err(response), Default::default()));
                Default::default()
            });
            // Past its deadline the gate admits the call without this probe
            // and drops its timings. The admission then queues behind the
            // probe in the same per-root lane, so a slow probe's split is
            // the only record of what that admission waited for.
            if KeyCheckResult::abandoned(&check)
                && check.is_unread()
                && timing.total() >= SLOW_ABANDONED_PROBE
            {
                log::warn!(
                    "slow step-key probe finished after the gate stopped waiting: request={request_id} root={} {}",
                    root.as_path().display(),
                    timing.summary()
                );
            }
            metrics.step_order.key_check_finished();
        });
        Ok(())
    }
}

pub(super) fn run(
    ctx: &AppContext,
    request_id: &str,
    call: LedgerCall,
    create_state: Option<State>,
    include_body: bool,
    sweep_due: bool,
) -> Result<Option<Admitted>, Response> {
    with_ledger(ctx, request_id, &call.key, sweep_due, |db, conn, _| {
        let admitted = ledger::admit_or_probe(
            conn,
            &call.key,
            &call.digest,
            call.scope.as_ref(),
            create_state,
            include_body,
        )?;
        Ok(admitted.map(|(admission, event_id)| {
            let undispatched = event_id.map(|event_id| Undispatched {
                db: db.clone(),
                key: call.key.clone(),
                event_id,
            });
            (admission, undispatched)
        }))
    })
}

/// Records a call that ended before its admission as cancelled and not
/// started, unless its key already names a call.
pub(super) fn run_cancelled(
    ctx: &AppContext,
    request_id: &str,
    call: &LedgerCall,
    include_body: bool,
) -> Result<Admission, Response> {
    with_ledger(ctx, request_id, &call.key, false, |_, conn, now| {
        ledger::admit_not_started(
            conn,
            &call.key,
            &call.digest,
            call.scope.as_ref(),
            "cancelled",
            include_body,
            now,
        )
    })
}

fn with_ledger<T>(
    ctx: &AppContext,
    request_id: &str,
    key: &ledger::Key,
    sweep_due: bool,
    admit: impl FnOnce(&Arc<DbMutex>, &rusqlite::Connection, i64) -> rusqlite::Result<T>,
) -> Result<T, Response> {
    // A keyed read needs the same durable admission as a keyed writer.
    if let Some(refusal) = ctx.database_runtime_refusal(request_id, "bash") {
        return Err(refusal);
    }
    let unavailable = |message| {
        Response::error_with_data(
            request_id,
            "database_unavailable",
            message,
            json!({"retryable":false}),
        )
    };
    let db = timing::slot(|| ctx.db()).ok_or_else(|| {
        unavailable("Call ledger is unavailable; no tool operation was performed.".to_owned())
    })?;
    let conn = timing::connection(|| db.lock()).map_err(|_| {
        Response::error(
            request_id,
            "database_unavailable",
            "Call ledger database mutex is poisoned",
        )
    })?;
    let now = ledger::now_ms();
    if sweep_due {
        ledger::sweep(&conn, now).map_err(|error| unavailable(error.to_string()))?;
    }
    ledger::reduce_expired(&conn, key, now)
        .and_then(|_| admit(&db, &conn, now))
        .map_err(|error| unavailable(error.to_string()))
}

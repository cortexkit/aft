use super::super::step_order::LedgerCall;
use super::admission_close::Undispatched;
use crate::context::AppContext;
use crate::db::call_ledger::{self as ledger, Admission, State};
use crate::protocol::Response;
use serde_json::json;

pub(super) type Admitted = (Admission, Option<Undispatched>);

pub(super) fn run(
    ctx: &AppContext,
    request_id: &str,
    call: LedgerCall,
    create_state: Option<State>,
    include_body: bool,
    sweep_due: bool,
) -> Result<Option<Admitted>, Response> {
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
    let db = ctx.db().ok_or_else(|| {
        unavailable("Call ledger is unavailable; no tool operation was performed.".to_owned())
    })?;
    let conn = db.lock().map_err(|_| {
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
    ledger::reduce_expired(&conn, &call.key, now)
        .and_then(|_| {
            ledger::admit_or_probe(
                &conn,
                &call.key,
                &call.digest,
                call.scope.as_ref(),
                create_state,
                include_body,
            )
        })
        .map(|result| {
            result.map(|(admission, event_id)| {
                (
                    admission,
                    event_id.map(|event_id| Undispatched {
                        db: db.clone(),
                        key: call.key,
                        event_id,
                    }),
                )
            })
        })
        .map_err(|error| unavailable(error.to_string()))
}

//! The executor job that records a keyed call's terminal reply. The ledger
//! proxy holds the reply until this job has committed it.

use super::{admission_close, LedgerCall};
use crate::context::AppContext;
use crate::db::call_ledger::{self as ledger, ParsedTerminal, RecordedFrame, State};
use crate::protocol::Response;
use serde_json::json;
use std::time::Instant;
use subc_protocol::FrameType;

pub(super) fn durably_withdrawn(call: &LedgerCall) -> Option<&'static str> {
    call.withdrawn
        .filter(|reason| matches!(*reason, "withdrawn" | "scope_ended"))
}

impl super::LedgerEdge {
    pub(in crate::subc) fn withdrawn_shell_completion(
        &self,
        route: super::super::RouteChannel,
        corr: u64,
        ver: u8,
        flags: subc_protocol::Flags,
    ) -> Option<Result<subc_protocol::Frame, subc_protocol::FrameBuildError>> {
        let calls = self.calls.lock().unwrap();
        let call = calls.get(&(route, corr)).filter(|call| call.shell)?;
        let record = ledger::not_started(&call.key, durably_withdrawn(call)?);
        Some(subc_protocol::Frame::build_with_version(
            ver,
            record.ty,
            flags,
            route.channel,
            route.epoch,
            corr,
            record.body,
        ))
    }
}

/// Settles `call` with `record`. `source` is the complete tool result to keep
/// for replay, and `projection_error` why it could not be read. A `detached`
/// call already got a held reply. `told_to_retry` marks a refusal because AFT is
/// restarting: a call that never started then gives its key back instead.
pub(super) fn run(
    ctx: &AppContext,
    call: &LedgerCall,
    detached: bool,
    told_to_retry: bool,
    record: RecordedFrame,
    source: Option<Vec<u8>>,
    projection_error: Option<String>,
) -> Response {
    let unavailable =
        |message: String| Response::error("ledger-settle", "database_unavailable", message);
    if let Some(error) = projection_error {
        return unavailable(error);
    }
    let Some(db) = ctx.db() else {
        return unavailable("Call ledger is unavailable".to_owned());
    };
    // Parsed in the running job, so a queue of replies holds only their bytes,
    // and before taking the lock that every project's calls share.
    let mut terminal = ParsedTerminal::new(record);
    let inferred = terminal.outcome();
    let is_response = terminal.frame().ty == FrameType::Response;
    let Ok(conn) = db.lock() else {
        return unavailable("Call ledger database mutex is poisoned".to_owned());
    };
    if told_to_retry {
        let row = ledger::get(&conn, &call.key).ok().flatten();
        if let Some(freed) = row.and_then(|row| admission_close::free_unapproved(&conn, &row)) {
            return freed;
        }
    }
    let decide = |row: Option<&ledger::Row>| {
        if call.withdrawn == Some("cancelled") {
            return ("not_started".into(), Some("cancelled"));
        }
        if row.is_some_and(|row| row.state == State::Prepared && !detached) {
            let expired = Instant::now() >= call.expires_at;
            return (
                "bash_denied_untrusted".into(),
                Some(if expired { "expired" } else { "denied" }),
            );
        }
        // An untrusted route's reply omits the native error code, which the
        // tool run saved on the row.
        let saved = row
            .filter(|_| is_response && inferred == "unknown")
            .and_then(|row| row.outcome.clone())
            .filter(|outcome| outcome != "ok");
        (saved.unwrap_or(inferred), None)
    };
    let settled = ledger::settle_terminal(
        &conn,
        &call.key,
        &mut terminal,
        source.as_deref(),
        ledger::now_ms(),
        decide,
    );
    let already_recorded = || {
        ledger::get_for_replay(&conn, &call.key)
            .ok()
            .flatten()
            .is_some_and(|row| {
                // The original route already got a held reply. If the ledger
                // has settled, that late result wins and the frame from the
                // old wait is obsolete.
                (detached && row.state == State::Settled)
                    || (row.tool_result_source == source
                        && row.frame.is_some_and(|frame| {
                            frame.ty == terminal.frame().ty && frame.body == terminal.frame().body
                        }))
            })
    };
    match settled {
        Ok((true, outcome)) => Response::success("ledger-settle", json!({"outcome": outcome})),
        Ok((false, outcome)) if already_recorded() => {
            Response::success("ledger-settle", json!({"outcome": outcome}))
        }
        Ok((false, _)) => unavailable("Call ledger did not retain this terminal result".to_owned()),
        Err(error) => unavailable(error.to_string()),
    }
}

//! Repeats of a keyed call that is still running: they wait for its row to
//! settle and then replay its result.

use crate::db::call_ledger::{self as ledger, Key, Row, State};

/// What one read of a waiting repeat's row found.
pub(super) enum AttachRead {
    /// The ledger could not be read.
    Unavailable,
    /// The row this repeat attached to no longer exists: it was acknowledged
    /// and deleted, and its key may since name another call.
    Gone,
    Running,
    Settled(Box<Row>),
}

/// Reads the row admitted as `event_id`; any other row under `key` is a later
/// call and never this repeat's result.
pub(super) fn read(
    ctx: &crate::context::AppContext,
    key: &Key,
    event_id: &str,
    include_tool_result_body: bool,
) -> AttachRead {
    let Some(db) = ctx.db() else {
        return AttachRead::Unavailable;
    };
    let Ok(conn) = db.lock() else {
        return AttachRead::Unavailable;
    };
    let row = if include_tool_result_body {
        ledger::get_for_replay(&conn, key)
    } else {
        ledger::get(&conn, key)
    };
    match row {
        Err(_) => AttachRead::Unavailable,
        Ok(Some(row)) if row.event_id == event_id => {
            if row.state == State::Settled {
                AttachRead::Settled(Box::new(row))
            } else {
                AttachRead::Running
            }
        }
        Ok(_) => AttachRead::Gone,
    }
}

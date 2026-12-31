//! Link a saved card to a particular ledger event, not to a reusable call key.
use super::{Key, Row, State};
use crate::db::access_asks::AskKey;
use rusqlite::{params, Connection, OptionalExtension};
use std::sync::LazyLock;
use tokio::sync::Notify;

pub(super) const RESTART_REASON: &str = "restart_before_dispatch";

/// A durable withdrawal marker was committed. The approval-card sweep still
/// reads aft.db, so it can retry after a transport failure or another restart.
pub static WAKE: LazyLock<Notify> = LazyLock::new(Notify::new);

pub(super) fn wake_if(marked: bool) {
    if marked {
        WAKE.notify_one();
    }
}

/// Store the link in the ask's pending permission data, not in the request an
/// older AFT can replay verbatim. The permission decoder ignores extra members.
/// Do not reassign a card once its outcome has been returned to the caller.
pub fn attach(conn: &Connection, ask: &AskKey, key: Option<&Key>) -> rusqlite::Result<()> {
    let event = key.map(|key| super::get(conn, key)).transpose()?.flatten();
    let link = event.map(|row| {
        serde_json::json!({"carrier": row.key.carrier, "key": row.key.call_key, "event": row.event_id})
            .to_string()
    });
    conn.prepare_cached(
        "UPDATE access_asks SET pending = CASE WHEN ?5 IS NULL
             THEN json_remove(pending, '$._aft_ledger')
             ELSE json_set(pending, '$._aft_ledger', json(?5)) END
         WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND args_hash=?4 AND call_key IS NOT NULL
         AND json_extract(pending, '$.escapes_level') IS NOT NULL
         AND json_extract(pending, '$._aft_ledger.withdraw') IS NULL",
    )?
    .execute(params![
        ask.scope.owner,
        ask.scope.scope_ref,
        ask.scope.epoch.to_string(),
        ask.args_hash,
        link
    ])?;
    Ok(())
}

pub fn ended_call(conn: &Connection, ask: &AskKey) -> rusqlite::Result<Option<String>> {
    conn.prepare_cached(
        "SELECT json_extract(pending, '$._aft_ledger.key') FROM access_asks
         WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND args_hash=?4
         AND json_extract(pending, '$._aft_ledger.withdraw')=1",
    )?
    .query_row(
        params![
            ask.scope.owner,
            ask.scope.scope_ref,
            ask.scope.epoch.to_string(),
            ask.args_hash
        ],
        |row| row.get(0),
    )
    .optional()
}

pub fn person_stopped(conn: &Connection, ask: &AskKey) -> rusqlite::Result<bool> {
    conn.prepare_cached(
        "SELECT COALESCE(json_extract(pending, '$._aft_ledger.person_stopped'), 0)
         FROM access_asks WHERE owner=?1 AND scope_ref=?2 AND epoch=?3 AND args_hash=?4",
    )?
    .query_row(
        params![
            ask.scope.owner,
            ask.scope.scope_ref,
            ask.scope.epoch.to_string(),
            ask.args_hash
        ],
        |row| row.get(0),
    )
    .optional()
    .map(|stopped| stopped.unwrap_or(false))
}

pub(super) fn mark(
    conn: &Connection,
    key: &Key,
    event: &str,
    person_stopped: bool,
) -> rusqlite::Result<bool> {
    Ok(conn
        .prepare_cached(
            "UPDATE access_asks SET pending=json_set(pending, '$._aft_ledger.withdraw', 1,
                 '$._aft_ledger.person_stopped', ?4)
         WHERE call_key IS NOT NULL AND json_valid(pending)
         AND json_extract(pending, '$._aft_ledger.carrier')=?1
         AND json_extract(pending, '$._aft_ledger.key')=?2
         AND json_extract(pending, '$._aft_ledger.event')=?3
         AND json_extract(pending, '$._aft_ledger.withdraw') IS NULL",
        )?
        .execute(params![key.carrier, key.call_key, event, person_stopped])?
        > 0)
}

pub(super) fn mark_recovered(conn: &Connection, row: &Row) -> rusqlite::Result<bool> {
    if row.state == State::Settled
        && row.outcome.as_deref() == Some("not_started")
        && row.frame.as_ref().is_some_and(|frame| {
            super::parse_body(&frame.body)["detail"]["reason"] == RESTART_REASON
        })
    {
        return mark(conn, &row.key, &row.event_id, false);
    }
    Ok(false)
}

pub(super) fn mark_page_entry(
    conn: &Connection,
    key: &Key,
    entry: &serde_json::Value,
) -> rusqlite::Result<bool> {
    if entry["kind"] == "not_started" && entry["reason"] == RESTART_REASON {
        if let Some(event_id) = entry["event_id"].as_str() {
            return mark(conn, key, event_id, false);
        }
    }
    Ok(false)
}

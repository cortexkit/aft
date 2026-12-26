//! What reading one `late_results` page costs in prepared statements and
//! loaded columns, and that the reply holds exactly the stored entries.

use super::tests::{database, scope};
use super::*;
use cortexkit_role_tool_provider::{late_results::LateEntry, result::HeldReply};
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

const NOW: i64 = 100;
/// Text that looks like the reply's own member, to check how the reply is put together.
const INCARNATION: &str = r#"start "entries":[ 1"#;

/// `rows` entries in cursor order: every fourth is a held update, the others
/// are results. Each result's stored reply is far larger than its entry.
fn ledger(rows: usize) -> Connection {
    let conn = database();
    let owner = scope("owner");
    for index in 0..rows {
        let key = Key {
            carrier: "carrier".into(),
            call_key: format!("call-{index}"),
        };
        admit(&conn, &key, "digest", Some(&owner), State::DispatchStarted).unwrap();
        if index % 4 == 3 {
            add_held_update(&conn, &key, &owner);
            continue;
        }
        let body = json!({"isError": false, "content": [{"type": "text", "text": "é\"kept"}]});
        let frame = RecordedFrame {
            ty: FrameType::Response,
            body: body.to_string().into_bytes(),
        };
        settle(&conn, &key, &frame, "ok", None, NOW).unwrap();
        conn.execute(
            "UPDATE call_ledger SET frame_body=zeroblob(20000) WHERE call_key=?1",
            [&key.call_key],
        )
        .unwrap();
    }
    conn
}

fn add_held_update(conn: &Connection, key: &Key, owner: &ScopeIdentity) {
    let entry = LateEntry::new_held(
        &owner.owner,
        &owner.scope_ref,
        owner.scope_epoch,
        &key.carrier,
        &key.call_key,
        format!("held-{}", key.call_key),
        NOW as u64,
        HeldReply::new("running"),
    );
    conn.execute(
        "INSERT INTO call_ledger_ack(custodian,last_seq) VALUES (?1,1)
         ON CONFLICT(custodian) DO UPDATE SET last_seq=last_seq+1",
        [&key.carrier],
    )
    .unwrap();
    let seq = head_seq(conn, &key.carrier).unwrap();
    conn.execute(
        "INSERT INTO call_ledger_updates
         (carrier,call_key,approval_key,ordinal,custodian,seq,event_id,settled_at,entry)
         VALUES (?1,?2,'approval',1,?1,?3,?4,?5,?6)",
        params![
            key.carrier,
            key.call_key,
            bind_u64(seq).unwrap(),
            entry.event_id,
            NOW,
            serde_json::to_string(&entry).unwrap()
        ],
    )
    .unwrap();
}

fn read_page(conn: &Connection, max_body: usize) -> Vec<u8> {
    late_results(conn, "carrier", INCARNATION, None, None, NOW, max_body)
        .unwrap()
        .unwrap()
}

/// The reply for the first `count` stored entries, encoded in one piece.
fn reply_for(conn: &Connection, count: usize, more: bool, seq: Option<u64>) -> Vec<u8> {
    let stored = conn
        .prepare(
            "SELECT seq,late_entry FROM call_ledger WHERE late_entry IS NOT NULL
             UNION ALL SELECT seq,entry FROM call_ledger_updates ORDER BY seq",
        )
        .unwrap()
        .query_map([], |row| Ok((read_u64(row, 0)?, row.get::<_, String>(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    let stored = &stored[..count];
    let entries: Vec<Value> = stored
        .iter()
        .map(|(_, entry)| serde_json::from_str(entry).unwrap())
        .collect();
    let last = stored.last().map_or(0, |(seq, _)| *seq);
    serde_json::to_vec(&json!({
        "entries": entries,
        "cursor": {"provider_incarnation": INCARNATION, "seq": seq.unwrap_or(last)},
        "more": more,
    }))
    .unwrap()
}

#[test]
fn a_page_prepares_each_lookup_once_and_never_loads_the_stored_replies() {
    let cost = |rows: usize| {
        let mut conn = ledger(rows);
        let selects = Arc::new(AtomicUsize::new(0));
        let reply_reads = Arc::new(AtomicUsize::new(0));
        let (select, reply_read) = (Arc::clone(&selects), Arc::clone(&reply_reads));
        // SQLite asks this once per SELECT and per column that it prepares.
        conn.authorizer(Some(move |context: AuthContext<'_>| {
            match context.action {
                AuthAction::Select => select.fetch_add(1, Ordering::SeqCst),
                AuthAction::Read {
                    column_name: "frame_body",
                    ..
                } => reply_read.fetch_add(1, Ordering::SeqCst),
                _ => 0,
            };
            Authorization::Allow
        }))
        .unwrap();
        let reply = read_page(&conn, usize::MAX);
        conn.authorizer(None::<fn(AuthContext<'_>) -> Authorization>)
            .unwrap();
        assert_eq!(reply, reply_for(&conn, rows, false, None), "{rows} rows");
        assert_eq!(reply_reads.load(Ordering::SeqCst), 0, "{rows} rows");
        selects.load(Ordering::SeqCst)
    };
    let few = cost(4);
    assert!(few > 0);
    assert_eq!(cost(64), few);
    assert_eq!(cost(LATE_RESULTS_PAGE_MAX as usize), few);
}

#[test]
fn a_page_takes_every_entry_that_fits_its_limit_and_no_more() {
    let conn = ledger(8);
    // The bound allows for the longest cursor, whatever the real one is.
    let exact = reply_for(&conn, 8, false, Some(u64::MAX)).len();
    assert_eq!(read_page(&conn, exact), reply_for(&conn, 8, false, None));
    assert_eq!(read_page(&conn, exact - 1), reply_for(&conn, 7, true, None));
}

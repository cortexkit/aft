//! What one keyed call costs on the shared connection: counted statements,
//! parses and hints, and what the stored row looks like afterwards.

use super::tests::{database, key, scope};
use super::*;
use std::sync::{Arc, Mutex};

const SETTLED_AT: i64 = 100;
const EXPIRED: i64 = SETTLED_AT + RETENTION_MS;

/// Every statement the connection finishes, in order.
fn log_statements(conn: &mut Connection) -> Arc<Mutex<Vec<String>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    conn.trace_v2(
        rusqlite::trace::TraceEventCodes::SQLITE_TRACE_PROFILE,
        Some(move |event: rusqlite::trace::TraceEvent<'_>| {
            if let rusqlite::trace::TraceEvent::Profile(statement, _) = event {
                sink.lock().unwrap().push(statement.sql().to_string());
            }
        }),
    )
    .unwrap();
    log
}

fn take(log: &Mutex<Vec<String>>) -> Vec<String> {
    std::mem::take(&mut log.lock().unwrap())
}

fn starting(statements: &[String], prefix: &str) -> usize {
    statements
        .iter()
        .filter(|sql| sql.starts_with(prefix))
        .count()
}

fn row_reads(statements: &[String]) -> usize {
    starting(statements, "SELECT digest,state,")
}

fn frame(ty: FrameType, body: &[u8]) -> RecordedFrame {
    RecordedFrame {
        ty,
        body: body.to_vec(),
    }
}

fn success() -> RecordedFrame {
    frame(
        FrameType::Response,
        br#"{ "isError":false,"content":[{"type":"text","text":"kept"}] }"#,
    )
}

fn admit_running(conn: &Connection, call: &Key, owner: Option<&ScopeIdentity>) {
    assert!(matches!(
        admit(conn, call, "digest", owner, State::DispatchStarted).unwrap(),
        Admission::New
    ));
}

/// The whole stored row, so two of them can be compared column by column.
fn stored(conn: &Connection, call: &Key) -> Vec<rusqlite::types::Value> {
    let mut statement = conn
        .prepare("SELECT * FROM call_ledger WHERE carrier=?1 AND call_key=?2")
        .unwrap();
    let columns = statement.column_count();
    statement
        .query_row(params![call.carrier, call.call_key], |row| {
            (0..columns).map(|index| row.get(index)).collect()
        })
        .unwrap()
}

#[test]
fn an_admission_visit_reads_its_row_once_whatever_it_decides() {
    let mut conn = database();
    let owner = scope("owner");
    let call = key("carrier");
    let log = log_statements(&mut conn);
    let visit = |digest: &str, state: Option<State>, now: i64| {
        take(&log);
        let decided = admit_or_probe(&conn, &call, digest, Some(&owner), state, true, now).unwrap();
        let statements = take(&log);
        assert_eq!(row_reads(&statements), 1, "{statements:#?}");
        assert_eq!(starting(&statements, "BEGIN"), 1, "{statements:#?}");
        assert!(conn.is_autocommit());
        decided.map(|(admission, _)| admission)
    };
    // The step probe leaves the key unclaimed; the admission after it is a
    // separate decision that claims it.
    assert!(visit("digest", None, 1).is_none());
    assert!(matches!(
        visit("digest", Some(State::DispatchStarted), 1),
        Some(Admission::New)
    ));
    assert!(matches!(
        visit("digest", None, 1),
        Some(Admission::Repeat(_))
    ));
    assert!(matches!(
        visit("other", Some(State::DispatchStarted), 1),
        Some(Admission::Conflict)
    ));
    settle(&conn, &call, &success(), "ok", None, SETTLED_AT).unwrap();
    assert!(matches!(
        visit("digest", None, EXPIRED),
        Some(Admission::Repeat(row)) if row.frame.as_ref().unwrap().ty == FrameType::Error
    ));
}

#[test]
fn a_visit_keeps_the_expiry_it_applies_even_when_it_ends_early() {
    for (digest, state) in [
        ("digest", None),
        ("digest", Some(State::DispatchStarted)),
        ("other", None),
        ("other", Some(State::DispatchStarted)),
    ] {
        let conn = database();
        let owner = scope("owner");
        let call = key("carrier");
        admit_running(&conn, &call, Some(&owner));
        let source = br#"{"content":[{"type":"text","text":"source"}],"isError":false}"#;
        assert!(settle_with_tool_result_source(
            &conn,
            &call,
            &success(),
            "ok",
            None,
            SETTLED_AT,
            Some(source),
        )
        .unwrap());

        let visit = |now| {
            admit_or_probe(&conn, &call, digest, Some(&owner), state, true, now)
                .unwrap()
                .unwrap()
                .0
        };
        let kept = stored(&conn, &call);
        visit(EXPIRED - 1);
        assert_eq!(stored(&conn, &call), kept, "the result is not due yet");

        let decided = visit(EXPIRED);
        let row = get_for_replay(&conn, &call).unwrap().unwrap();
        assert_eq!(
            row.frame.as_ref().unwrap().body,
            not_retained(&call, "ok").body
        );
        assert!(row.tool_result_source.is_none());
        let entry: Value = serde_json::from_str(row.late_entry.as_deref().unwrap()).unwrap();
        assert_eq!(entry["kind"], "expired");
        assert_eq!(entry["reduced"], true);
        assert!(entry.get("result").is_none());
        match decided {
            Admission::Repeat(replayed) => {
                assert_eq!(digest, "digest");
                assert_eq!(format!("{replayed:?}"), format!("{row:?}"));
            }
            Admission::Conflict => assert_eq!(digest, "other"),
            Admission::New => panic!("the key is taken"),
        }
    }
}

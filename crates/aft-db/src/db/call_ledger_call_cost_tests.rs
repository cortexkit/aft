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

#[test]
fn settling_a_parsed_terminal_reads_once_parses_nothing_and_stores_the_same_row() {
    let bodies: [&[u8]; 6] = [
        br#"{ "isError":false,"content":[{"type":"text","text":"kept"}] }"#,
        "{\"content\":[],\"structuredContent\":{\"success\":true,\"n\":1.50e3,\"big\":18446744073709551615,\"t\":\"\\u00e9\\n\u{1F980}\"}}".as_bytes(),
        br#"{"isError":true,"errorCode":"not_found","b":1,"a":2,"a":3}"#,
        br#"{"isError":true,"content":[]}"#,
        br#"{"code":"request_cancelled","message":"stopped"}"#,
        b"not json",
    ];
    for ty in [FrameType::Response, FrameType::Error, FrameType::StreamEnd] {
        for body in bodies {
            for owner in [None, Some(scope("owner"))] {
                let recorded = frame(ty, body);
                let call = key("carrier");
                let mut conn = database();
                let reference = database();
                for conn in [&conn, &reference] {
                    admit_running(conn, &call, owner.as_ref());
                    conn.execute("UPDATE call_ledger SET event_id='event'", [])
                        .unwrap();
                }
                let expected = outcome(&recorded);
                assert!(settle(&reference, &call, &recorded, &expected, None, SETTLED_AT).unwrap());

                BODY_PARSES.with(|parses| parses.set(0));
                let mut terminal = ParsedTerminal::new(recorded);
                assert_eq!(terminal.outcome(), expected);
                assert_eq!(BODY_PARSES.with(|parses| parses.replace(0)), 1);
                let log = log_statements(&mut conn);
                let inferred = terminal.outcome();
                let settled =
                    settle_terminal(&conn, &call, &mut terminal, None, SETTLED_AT, |row| {
                        assert_eq!(row.unwrap().state, State::DispatchStarted);
                        (inferred, None)
                    })
                    .unwrap();
                assert_eq!(settled, (true, expected));
                let statements = take(&log);
                assert_eq!(row_reads(&statements), 1, "{statements:#?}");
                assert_eq!(
                    BODY_PARSES.with(|parses| parses.get()),
                    0,
                    "nothing is parsed while the connection is locked"
                );
                assert_eq!(stored(&conn, &call), stored(&reference, &call));
            }
        }
    }
}

#[test]
fn settling_a_parsed_terminal_reports_the_decision_without_touching_a_settled_or_absent_row() {
    let conn = database();
    let call = key("carrier");
    let attempt = |present: bool| {
        let mut terminal = ParsedTerminal::new(success());
        settle_terminal(&conn, &call, &mut terminal, None, 200, |row| {
            assert_eq!(row.is_some(), present);
            ("decided".into(), None)
        })
        .unwrap()
    };
    assert_eq!(attempt(false), (false, "decided".into()));
    admit_running(&conn, &call, Some(&scope("owner")));
    settle(&conn, &call, &success(), "ok", None, SETTLED_AT).unwrap();
    let before = stored(&conn, &call);
    assert_eq!(attempt(true), (false, "decided".into()));
    assert_eq!(stored(&conn, &call), before);
    assert!(conn.is_autocommit());
}

/// A finished task of a call whose own reply settles it, the usual case.
#[test]
fn observing_a_live_calls_task_neither_reserves_the_writer_nor_hints() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let mut conn = Connection::open(&path).unwrap();
    crate::db::run_migrations(&mut conn).unwrap();
    ensure_first_reply_held(&conn).unwrap();
    conn.execute_batch("PRAGMA journal_mode=WAL").unwrap();
    let call = key("carrier");
    admit_running(&conn, &call, Some(&scope("owner")));
    link_task(&conn, &call, "task").unwrap();
    let before = stored(&conn, &call);

    // While another process holds the write reservation, an observation that
    // asked for it would fail instead of answering.
    let writer = Connection::open(&path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    conn.busy_timeout(std::time::Duration::ZERO).unwrap();
    let hints = SETTLED_HINTS.with(|hints| hints.get());
    for result in [None, Some(success())] {
        assert!(!observe_task(
            &conn,
            &call.carrier,
            &call.call_key,
            "task",
            result.as_ref(),
            "ok",
        )
        .unwrap());
    }
    writer.execute_batch("ROLLBACK").unwrap();

    // A detached call is recovered, but there is no result to settle it with.
    conn.execute("UPDATE call_ledger SET recovered=1", [])
        .unwrap();
    writer.execute_batch("BEGIN IMMEDIATE").unwrap();
    assert!(observe_task(
        &conn,
        &call.carrier,
        &call.call_key,
        "task",
        None,
        "unknown"
    )
    .unwrap());
    writer.execute_batch("ROLLBACK").unwrap();
    assert_eq!(SETTLED_HINTS.with(|hints| hints.get()), hints);
    conn.execute("UPDATE call_ledger SET recovered=0", [])
        .unwrap();
    assert_eq!(stored(&conn, &call), before);

    // A real settlement still hints, once.
    conn.execute("UPDATE call_ledger SET recovered=1", [])
        .unwrap();
    assert!(observe_task(
        &conn,
        &call.carrier,
        &call.call_key,
        "task",
        Some(&success()),
        "ok"
    )
    .unwrap());
    assert_eq!(SETTLED_HINTS.with(|hints| hints.get()), hints + 1);
    assert_eq!(get(&conn, &call).unwrap().unwrap().state, State::Settled);
}

#[test]
fn an_observation_rechecks_the_call_after_reserving_the_writer() {
    let conn = database();
    let call = key("carrier");
    admit_running(&conn, &call, Some(&scope("owner")));
    link_task(&conn, &call, "task").unwrap();
    conn.execute("UPDATE call_ledger SET recovered=1", [])
        .unwrap();
    let racing = call.clone();
    AFTER_LEDGER_READ.with(|slot| {
        *slot.borrow_mut() = Some(Box::new(move |conn| {
            assert!(settle(conn, &racing, &success(), "first", None, SETTLED_AT).unwrap());
        }))
    });
    let observation = observe_task_with_tool_result_source(
        &conn,
        &call.carrier,
        &call.call_key,
        "task",
        Some(&success()),
        "second",
        None,
        None,
    )
    .unwrap();
    assert!(!observation.recovered && !observation.delivered_held_result);
    let row = get(&conn, &call).unwrap().unwrap();
    assert_eq!(row.outcome.as_deref(), Some("first"));
    assert_eq!(row.seq, Some(1));
}

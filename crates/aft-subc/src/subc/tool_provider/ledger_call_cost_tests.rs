//! How often one keyed call reads and writes its ledger row, counted from the
//! statements that finish on its connection.

use super::super::note_native_outcome;
use super::*;
use std::sync::Mutex;

fn log_statements(ctx: &crate::context::AppContext) -> Arc<Mutex<Vec<String>>> {
    let log = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&log);
    ctx.db()
        .unwrap()
        .lock()
        .unwrap()
        .trace_v2(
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

fn starting(log: &Mutex<Vec<String>>, prefix: &str) -> usize {
    log.lock()
        .unwrap()
        .iter()
        .filter(|sql| sql.starts_with(prefix))
        .count()
}

/// The step probe, the admission and the settlement each decide on their own
/// read of the row, and none of them reads it twice.
#[tokio::test]
async fn a_keyed_call_reads_its_row_once_per_ledger_visit() {
    for stepped in [false, true] {
        let mut call = ledger_edge_fixture("one-read-per-visit");
        let log = log_statements(&call.ctx);
        let body = if stepped {
            stepped_keyed_read(&call.key.call_key)
        } else {
            keyed_read(7, &call.key.call_key).body().unwrap().clone()
        };
        let mut waits = persistence::DatabaseWaits::default();
        call.admit_with_database_wait(request(7, &body), &mut waits);
        if stepped {
            let resumed = tokio::time::timeout(
                Duration::from_secs(30),
                call.metrics.step_order.next_dispatch(),
            )
            .await
            .expect("the step probe must answer");
            assert!(matches!(resumed.resume, step_order::Resume::Allowed));
            call.admit_with_step_and_database_wait(resumed.frame, Some(resumed.resume), &mut waits);
        }
        tokio::time::timeout(Duration::from_secs(30), call.ready.recv())
            .await
            .unwrap()
            .unwrap();

        let (actual, mut socket) = tokio::sync::mpsc::channel(8);
        let (writer, proxy) = call
            .edge
            .proxy(actual, call.executor.clone(), call.metrics.clone());
        let reply = json!({"content":[{"type":"text","text":"done"}],"isError":false});
        send_reliable_writer_frame(&writer, &call.metrics, response(42, 1, 7, reply), "test")
            .await
            .unwrap();
        assert_eq!(next_frame(&mut socket).await.header.corr, 7);
        assert_eq!(
            starting(&log, "SELECT digest,state,"),
            if stepped { 3 } else { 2 },
            "{:#?}",
            log.lock().unwrap()
        );
        drop(writer);
        proxy.await.unwrap();
        assert_eq!(
            row(&call.ctx, &call.key).unwrap().outcome.as_deref(),
            Some("ok")
        );
    }
}

/// Both admission visits answer an expired key from the reduced row, and keep
/// the reduction even when the visit ends in a conflict.
#[test]
fn an_expired_result_is_reduced_by_the_visit_that_finds_it() {
    for (digest, create) in [
        ("digest", None),
        ("digest", Some(State::DispatchStarted)),
        ("other", None),
        ("other", Some(State::DispatchStarted)),
    ] {
        let call = ledger_edge_fixture("expired-visit");
        admit_running(&call.ctx, &call.key);
        call.with_conn(|conn| {
            let settled_at = ledger::now_ms() - ledger::RETENTION_MS;
            assert!(ledger::settle(
                conn,
                &call.key,
                &recorded("too old to replay"),
                "ok",
                None,
                settled_at
            )
            .unwrap());
        });
        let visit = super::super::ledger_admission::run(
            &call.ctx,
            "expired",
            step_order::LedgerCall {
                key: call.key.clone(),
                digest: digest.into(),
                scope: None,
            },
            create,
            true,
        );
        let Ok(Some((decided, None))) = visit else {
            panic!("the key is taken")
        };
        let reduced = ledger::not_retained(&call.key, "ok").body;
        match decided {
            ledger::Admission::Repeat(row) => {
                assert_eq!(digest, "digest");
                assert_eq!(row.frame.unwrap().body, reduced);
            }
            ledger::Admission::Conflict => assert_eq!(digest, "other"),
            ledger::Admission::New => panic!("the key is taken"),
        }
        assert_eq!(
            row(&call.ctx, &call.key).unwrap().frame.unwrap().body,
            reduced
        );
    }
}

/// Removing expired rows is storage maintenance's work, never the call's.
#[test]
fn admission_leaves_other_expired_rows_to_maintenance() {
    let call = ledger_edge_fixture("no-sweep");
    let expired = ledger::Key {
        call_key: "expired".into(),
        ..call.key.clone()
    };
    admit_running(&call.ctx, &expired);
    call.with_conn(|conn| {
        ledger::settle(conn, &expired, &recorded("old"), "ok", None, 1).unwrap();
    });
    let admitted = super::super::ledger_admission::run(
        &call.ctx,
        "admitted",
        step_order::LedgerCall {
            key: call.key.clone(),
            digest: "digest".into(),
            scope: None,
        },
        Some(State::DispatchStarted),
        true,
    );
    assert!(matches!(admitted, Ok(Some((ledger::Admission::New, _)))));
    assert!(row(&call.ctx, &expired).is_some());
}

fn failure(code: &str) -> crate::protocol::Response {
    crate::protocol::Response::error("run", code, "")
}

fn success() -> crate::protocol::Response {
    crate::protocol::Response::success("run", json!({}))
}

/// A first run's success neither writes the row nor waits for the connection.
#[test]
fn a_first_success_never_takes_the_shared_connection() {
    let call = ledger_edge_fixture("first-success");
    admit_running(&call.ctx, &call.key);
    let db = call.ctx.db().unwrap();
    let held = db.lock().unwrap();
    let before = held.total_changes();
    let (done, finished) = std::sync::mpsc::channel();
    let (ctx, key) = (call.ctx.clone(), call.key.clone());
    std::thread::spawn(move || {
        note_native_outcome(&ctx, Some(&key), &success(), false);
        done.send(()).unwrap();
    });
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("a success must not wait for the connection another project holds");
    assert_eq!(held.total_changes(), before);
}

/// Settles a call whose runs recorded `runs`, each with whether it may follow
/// an error, with a failed reply that carries no code.
async fn settled_without_a_code(runs: &[(crate::protocol::Response, bool)]) -> String {
    let call = admitted_call("codeless-reply").await;
    for (response, may_follow_error) in runs {
        note_native_outcome(&call.ctx, Some(&call.key), response, *may_follow_error);
    }
    let (actual, mut socket) = tokio::sync::mpsc::channel(8);
    let (writer, proxy) = call
        .edge
        .proxy(actual, call.executor.clone(), call.metrics.clone());
    let reply = json!({"content":[{"type":"text","text":"failed"}],"isError":true});
    send_reliable_writer_frame(&writer, &call.metrics, response(42, 1, 7, reply), "test")
        .await
        .unwrap();
    next_frame(&mut socket).await;
    drop(writer);
    proxy.await.unwrap();
    row(&call.ctx, &call.key).unwrap().outcome.unwrap()
}

#[tokio::test]
async fn a_saved_error_survives_to_settlement_unless_an_approved_run_succeeds() {
    let first = |response| (response, false);
    let approved = |response| (response, true);
    assert_eq!(
        settled_without_a_code(&[first(failure("not_found"))]).await,
        "not_found"
    );
    assert_eq!(settled_without_a_code(&[first(success())]).await, "unknown");
    assert_eq!(
        settled_without_a_code(&[
            first(failure("permission_required")),
            approved(failure("not_found")),
        ])
        .await,
        "not_found"
    );
    assert_eq!(
        settled_without_a_code(&[first(failure("permission_required")), approved(success()),])
            .await,
        "unknown",
        "the refused first run must not name the outcome of the approved one"
    );
}

/// A deferred reply saves only an error, before its settlement can run.
#[tokio::test]
async fn a_deferred_success_submits_no_outcome_write() {
    for saved in [None, Some("not_found")] {
        let call = ledger_edge_fixture("deferred-outcome");
        admit_running(&call.ctx, &call.key);
        let log = log_statements(&call.ctx);
        let route = route_key(42, 1);
        let root = call.routes[&route].root.clone();
        let mut registry = PendingSubcResponses::default();
        registry.register(PendingSubcResponse {
            custody_identity: None,
            io_budget: None,
            ledger_key: Some(call.key.clone()),
            route,
            corr: 7,
            flags: control_flags(),
            ver: PROTOCOL_VERSION,
            root: root.clone(),
            session_id: "session".into(),
            bare_name: "inspect".into(),
            watch: None,
            format_context: Default::default(),
            bind_trust: BindTrust::Untrusted,
            pending: crate::response_finalize::PendingResponse::polling(
                "run".into(),
                "session".into(),
                "inspect".into(),
                Box::new(move |_| Some(saved.map_or_else(success, failure))),
            ),
            surface_downgraded: false,
            phase_trace: PhaseTrace::new(Instant::now()),
            held_since: Instant::now(),
        });
        let resolved = registry.poll_ready(&call.executor);
        assert_eq!(resolved.len(), 1);
        let (writer, mut replies) = tokio::sync::mpsc::channel(8);
        for resolved in resolved {
            deliver_resolved_subc_response(
                &writer,
                resolved,
                &call.routes,
                &mut HashMap::new(),
                &call.executor,
                &ActiveToolCalls::default(),
                &Arc::new(tokio::sync::Notify::new()),
                &call.metrics,
                MAX_FRAME_BODY_LEN as usize,
            )
            .await
            .unwrap();
        }
        next_frame(&mut replies).await;
        // The lane runs one job at a time in order, so any outcome write has
        // finished once a later job has started.
        let (release, lane) = hold_lane(&call.executor, &root, Lane::CallLedger).await;
        release.send(()).unwrap();
        lane.await.unwrap();
        assert_eq!(
            starting(&log, "UPDATE call_ledger SET outcome"),
            usize::from(saved.is_some())
        );
        let row = row(&call.ctx, &call.key).unwrap();
        assert_eq!(row.outcome.as_deref(), saved);
        assert_eq!(row.state, State::DispatchStarted);
    }
}

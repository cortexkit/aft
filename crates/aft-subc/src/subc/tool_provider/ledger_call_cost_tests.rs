//! How often one keyed call reads and writes its ledger row, counted from the
//! statements that finish on its connection.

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
            false,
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

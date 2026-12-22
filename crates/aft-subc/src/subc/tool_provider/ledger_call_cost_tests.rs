//! How often one keyed call reads and writes its ledger row, counted from the
//! statements that finish on its connection.

use super::*;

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

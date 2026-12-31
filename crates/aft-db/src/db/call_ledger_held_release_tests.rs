//! Unit tests for releasing a restart-held call through the ledger.

use super::tests::{database, key, scope};
use super::*;

const TASK: &str = "bash-held";

fn released_frame() -> RecordedFrame {
    RecordedFrame {
        ty: FrameType::Response,
        body: br#"{"content":[{"type":"text","text":"released"}]}"#.to_vec(),
    }
}

/// A running bash call whose held reply was retained, as a runner restart leaves it.
fn held_bash(conn: &Connection, call: &Key, owner: &ScopeIdentity) {
    admit(conn, call, "digest", Some(owner), State::DispatchStarted).unwrap();
    link_task(conn, call, TASK).unwrap();
    let body = json!({
        "content": [],
        "held": {"reason": "running", "yielded": true, "detail": {"task_id": TASK}},
        "_aft_release_watch_available": true,
    });
    assert!(hold_running(conn, call, TASK, body.to_string().as_bytes(), true).unwrap());
}

fn bash_target() -> HeldReleaseTarget {
    HeldReleaseTarget::Bash {
        task_id: TASK.into(),
        watch_available: true,
        include_structured: true,
    }
}

fn set_frame(conn: &Connection, call: &Key, body: &Value) {
    conn.execute(
        "UPDATE call_ledger SET frame_type='Response',frame_body=?3 WHERE carrier=?1 AND call_key=?2",
        params![call.carrier, call.call_key, body.to_string().into_bytes()],
    )
    .unwrap();
}

#[test]
fn held_release_target_reads_a_running_bash_hold_only_in_its_own_scope() {
    let conn = database();
    let call = key("reserved:broca");
    held_bash(&conn, &call, &scope("reserved:core"));

    assert_eq!(
        held_release_target(&conn, &call, &scope("reserved:core")).unwrap(),
        Some(bash_target())
    );
    assert_eq!(
        held_release_target(&conn, &call, &scope("reserved:other")).unwrap(),
        None,
        "another scope must not find the hold"
    );
    assert_eq!(
        held_release_target(&conn, &key("reserved:thalamus"), &scope("reserved:core")).unwrap(),
        None,
        "another carrier must not find the hold"
    );
}

/// Which routes speak for a call recorded under epoch 7 of `reserved:core`'s scope.
pub(super) fn scope_cases() -> [(&'static str, ScopeIdentity, bool); 5] {
    let at = |scope_epoch| ScopeIdentity {
        scope_epoch,
        ..scope("reserved:core")
    };
    [
        ("same epoch", at(7), true),
        ("newer epoch", at(9), true),
        ("older epoch", at(6), false),
        (
            "other ref",
            ScopeIdentity {
                scope_ref: "another-ref".into(),
                ..at(9)
            },
            false,
        ),
        (
            "other owner",
            ScopeIdentity {
                owner: "reserved:other".into(),
                ..at(9)
            },
            false,
        ),
    ]
}

#[test]
fn held_release_accepts_the_calls_epoch_or_a_newer_one_of_the_same_scope() {
    for (case, route, accepted) in scope_cases() {
        for watch in [false, true] {
            let conn = database();
            let call = key("reserved:broca");
            let recorded = ScopeIdentity {
                scope_epoch: 7,
                ..scope("reserved:core")
            };
            let target = if watch {
                admit(
                    &conn,
                    &call,
                    "digest",
                    Some(&recorded),
                    State::DispatchStarted,
                )
                .unwrap();
                set_frame(
                    &conn,
                    &call,
                    &json!({"held": {"reason": "running"}, "_aft_restart_watch": {"params": {"task_id": TASK}}}),
                );
                HeldReleaseTarget::Watch(TASK.into())
            } else {
                held_bash(&conn, &call, &recorded);
                bash_target()
            };
            let release = |call: &Key| {
                release_held(
                    &conn,
                    call,
                    &route,
                    &target,
                    &released_frame(),
                    None,
                    |_| Ok(()),
                )
                .unwrap()
            };
            assert!(
                !release(&key("reserved:thalamus")),
                "{case}: another carrier"
            );
            assert_eq!(
                held_release_target(&conn, &call, &route).unwrap().as_ref(),
                accepted.then_some(&target),
                "{case}"
            );
            assert_eq!(release(&call), accepted, "{case}");
            let row = get(&conn, &call).unwrap().unwrap();
            assert_eq!(row.state == State::Settled, accepted, "{case}");
            assert_eq!(
                row.scope,
                Some(recorded),
                "{case}: the recorded scope stays"
            );
        }
    }
}

#[test]
fn withdraw_accepts_the_calls_epoch_or_a_newer_one_of_the_same_scope() {
    let recorded = ScopeIdentity {
        scope_epoch: 7,
        ..scope("reserved:core")
    };
    let call = key("reserved:broca");
    let ask = |conn: &Connection, call: &Key, route: Option<&ScopeIdentity>| {
        withdraw(conn, call, route, now_ms(), usize::MAX).unwrap()
    };
    for (case, route, permitted) in scope_cases() {
        let conn = database();
        held_bash(&conn, &call, &recorded);
        assert_eq!(
            ask(&conn, &key("reserved:thalamus"), Some(&route)),
            Withdrawal::UnknownCall,
            "{case}: another carrier"
        );
        let answer = ask(&conn, &call, Some(&route));
        if permitted {
            assert!(
                matches!(&answer, Withdrawal::Answer { kill_task: Some(task), .. } if task == TASK),
                "{case}: {answer:?}"
            );
        } else {
            assert_eq!(answer, Withdrawal::NotPermitted, "{case}");
        }
        let row = get(&conn, &call).unwrap().unwrap();
        assert_eq!(row.scope.as_ref(), Some(&recorded), "{case}");
    }

    // A scoped call needs a scoped route, and a call without a scope one without.
    let conn = database();
    held_bash(&conn, &call, &recorded);
    assert_eq!(ask(&conn, &call, None), Withdrawal::NotPermitted);
    let conn = database();
    admit(&conn, &call, "digest", None, State::Prepared).unwrap();
    assert_eq!(ask(&conn, &call, Some(&recorded)), Withdrawal::NotPermitted);
    assert!(matches!(ask(&conn, &call, None), Withdrawal::Answer { .. }));
}

#[test]
fn withdraw_of_a_waiting_call_records_it_under_its_own_epoch() {
    let recorded = ScopeIdentity {
        scope_epoch: 7,
        ..scope("reserved:core")
    };
    let call = key("reserved:broca");
    let waiting = |scope| {
        Some(WaitingCall {
            digest: "digest",
            scope,
        })
    };
    for (case, route, permitted) in scope_cases() {
        let conn = database();
        let ask = |waiter| {
            withdraw_with_waiter(
                &conn,
                &call,
                Some(&route),
                now_ms(),
                usize::MAX,
                waiter,
                false,
            )
            .unwrap()
        };
        let (answer, inserted) = ask(waiting(Some(&recorded)));
        assert_eq!(inserted, permitted, "{case}");
        let row = get(&conn, &call).unwrap();
        if permitted {
            let Withdrawal::Answer { body, .. } = &answer else {
                panic!("{case}: {answer:?}");
            };
            assert_eq!(
                serde_json::from_slice::<Value>(body).unwrap(),
                json!({"answer":"withdrawn"}),
                "{case}"
            );
            let row = row.unwrap();
            assert_eq!(row.scope.as_ref(), Some(&recorded), "{case}");
            assert_eq!(row.state, State::Settled, "{case}");
            assert_eq!(
                ask(None).0,
                Withdrawal::Answer {
                    body: body.clone(),
                    kill_task: None,
                    held_withdrawn: false,
                }
            );
        } else {
            assert_eq!(answer, Withdrawal::NotPermitted, "{case}");
            assert!(row.is_none(), "{case}: a refused call can still start");
        }
    }

    let conn = database();
    for (route, made_under) in [(None, Some(&recorded)), (Some(&recorded), None)] {
        let waiter = waiting(made_under);
        let refused =
            withdraw_with_waiter(&conn, &call, route, now_ms(), usize::MAX, waiter, false);
        assert_eq!(refused.unwrap(), (Withdrawal::NotPermitted, false));
        assert!(get(&conn, &call).unwrap().is_none());
    }
}

#[test]
fn held_release_target_classifies_watch_and_unsupported_holds() {
    let conn = database();
    let call = key("reserved:broca");
    let owner = scope("reserved:core");
    admit(&conn, &call, "digest", Some(&owner), State::DispatchStarted).unwrap();
    set_frame(
        &conn,
        &call,
        &json!({"held": {"reason": "running"}, "_aft_restart_watch": {"params": {"task_id": TASK}}}),
    );
    assert_eq!(
        held_release_target(&conn, &call, &owner).unwrap(),
        Some(HeldReleaseTarget::Watch(TASK.into()))
    );

    set_frame(&conn, &call, &json!({"held": {"reason": "consent"}}));
    assert_eq!(
        held_release_target(&conn, &call, &owner).unwrap(),
        Some(HeldReleaseTarget::Unsupported)
    );
}

#[test]
fn open_release_refuses_closed_withdrawn_and_unheld_rows() {
    let owner = scope("reserved:core");
    let call = key("reserved:broca");

    // No held reply at all.
    let conn = database();
    admit(&conn, &call, "digest", Some(&owner), State::DispatchStarted).unwrap();
    assert!(open_release(&conn, &call, &owner).unwrap().is_none());

    // A first reply that was not held.
    let conn = database();
    held_bash(&conn, &call, &owner);
    conn.execute("UPDATE call_ledger SET first_reply_held=0", [])
        .unwrap();
    assert!(open_release(&conn, &call, &owner).unwrap().is_none());

    // A recovery notice is not a releasable hold.
    let conn = database();
    held_bash(&conn, &call, &owner);
    set_frame(
        &conn,
        &call,
        &json!({"held": {"reason": "running"}, "_aft_recovery_notice": true}),
    );
    assert!(open_release(&conn, &call, &owner).unwrap().is_none());

    // A withdraw marks the hold before the task is killed.
    let conn = database();
    held_bash(&conn, &call, &owner);
    withdraw(&conn, &call, Some(&owner), now_ms(), usize::MAX).unwrap();
    assert!(open_release(&conn, &call, &owner).unwrap().is_none());
    assert!(!release_held(
        &conn,
        &call,
        &owner,
        &bash_target(),
        &released_frame(),
        None,
        |_| panic!("a withdrawn call must not gain a notice obligation"),
    )
    .unwrap());

    // A settled call.
    let conn = database();
    held_bash(&conn, &call, &owner);
    settle(&conn, &call, &released_frame(), "ok", None, now_ms()).unwrap();
    assert!(open_release(&conn, &call, &owner).unwrap().is_none());
}

#[test]
fn release_held_settles_once_with_its_notice_obligation_in_one_transaction() {
    let conn = database();
    let call = key("reserved:broca");
    let owner = scope("reserved:core");
    held_bash(&conn, &call, &owner);

    // The notice obligation fails: nothing commits, the hold stays open.
    let failed = release_held(
        &conn,
        &call,
        &owner,
        &bash_target(),
        &released_frame(),
        None,
        |_| Err(rusqlite::Error::QueryReturnedNoRows),
    );
    assert!(failed.is_err());
    let row = get(&conn, &call).unwrap().unwrap();
    assert_eq!(row.state, State::DispatchStarted);
    assert_eq!(
        held_release_target(&conn, &call, &owner).unwrap(),
        Some(bash_target())
    );

    // A target that no longer matches the row is refused.
    assert!(!release_held(
        &conn,
        &call,
        &owner,
        &HeldReleaseTarget::Watch(TASK.into()),
        &released_frame(),
        None,
        |_| panic!("a mismatched target must not gain a notice obligation"),
    )
    .unwrap());

    let mut notices = 0;
    assert!(release_held(
        &conn,
        &call,
        &owner,
        &bash_target(),
        &released_frame(),
        None,
        |_| {
            notices += 1;
            Ok(())
        },
    )
    .unwrap());
    assert_eq!(notices, 1);
    let row = get(&conn, &call).unwrap().unwrap();
    assert_eq!(row.state, State::Settled);
    assert_eq!(row.frame.unwrap().body, released_frame().body);

    // The call has its one terminal entry; a second release finds nothing.
    assert!(!release_held(
        &conn,
        &call,
        &owner,
        &bash_target(),
        &released_frame(),
        None,
        |_| panic!("a settled call must not gain a second notice obligation"),
    )
    .unwrap());
    assert_eq!(held_release_target(&conn, &call, &owner).unwrap(), None);
}

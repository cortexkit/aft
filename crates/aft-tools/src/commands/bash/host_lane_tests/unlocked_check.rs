use super::*;
use crate::db::DbMutex;
use crate::sandbox_spawn::sandbox_escape::registration_reads;
use std::cell::{Cell, RefCell};
use std::rc::Rc;

/// Run `work` on the shared connection from another thread, as another
/// agent's call would, and report whether it got the connection. The caller is
/// inside a filesystem read, so a launch that still holds the mutex there
/// fails this after the timeout.
fn as_other_user(
    db: &Arc<DbMutex>,
    work: impl FnOnce(&rusqlite::Connection) + Send + 'static,
) -> bool {
    let db = db.clone();
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        work(&db.lock().unwrap());
        let _ = done.send(());
    });
    finished.recv_timeout(Duration::from_secs(5)).is_ok()
}

fn record_root(conn: &rusqlite::Connection, root: &Path) {
    conn.execute(
        "INSERT INTO standing_roots(literal_path,resolved_target) VALUES (?1,?1)",
        [root.to_str().unwrap()],
    )
    .unwrap();
}

/// Launch `req` and run `change` from another thread during the `at`-th
/// worktree registration read, counted from zero. The second value says
/// whether the launch read that many registrations.
fn launch_with_change(
    ctx: &AppContext,
    req: &RawRequest,
    at: usize,
    change: impl FnOnce(&rusqlite::Connection) + Send + 'static,
) -> (Response, bool) {
    let db = ctx.db().unwrap();
    let changed = Rc::new(Cell::new(false));
    let (seen, change) = (Cell::new(0), RefCell::new(Some(change)));
    let response = {
        let changed = changed.clone();
        registration_reads::with_observer(
            move |_| {
                if seen.replace(seen.get() + 1) == at {
                    let change = change.borrow_mut().take().unwrap();
                    assert!(as_other_user(&db, change), "the change had to wait");
                    changed.set(true);
                }
            },
            || launch(req, ctx),
        )
    };
    (response, changed.get())
}

#[test]
fn sandbox_escape_worktree_reads_leave_the_database_to_other_callers() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    linked_worktree(&project, &base.join("linked"));
    grant(&ctx, &project, &[], &["seq"]);
    for (command, listed) in [("seq 2", true), ("uname -s", false)] {
        let req = request(command);
        let served = Rc::new(RefCell::new(Vec::new()));
        let response = {
            let (db, served) = (ctx.db().unwrap(), served.clone());
            registration_reads::with_observer(
                move |_| {
                    let ok = as_other_user(&db, |conn| {
                        conn.query_row("SELECT count(*) FROM standing_roots", [], |row| {
                            row.get::<_, i64>(0)
                        })
                        .unwrap();
                    });
                    served.borrow_mut().push(ok);
                },
                || launch(&req, &ctx),
            )
        };
        if listed {
            assert_header(&output(&ctx, &req, &response));
        } else {
            card(&response);
        }
        // The saved-program check and the card each make at least one read.
        let served = served.borrow();
        assert!(served.len() >= 2, "{command}: {served:?}");
        assert!(served.iter().all(|ok| *ok), "{command}: {served:?}");
    }
}

#[test]
fn sandbox_escape_revoke_during_the_unlocked_check_wins() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    linked_worktree(&project, &base.join("linked"));
    use aft_engine::test_bridge::bash_remote::EscalationGrantStoreTestExt as _;
    use aft_engine::test_bridge::display_data::AppContextTestExt as _;
    let req = request("seq 2");
    // Revoke at each read in turn, so also during the last filesystem pass
    // before the launch is bound.
    for at in 0.. {
        let id = grant(&ctx, &project, &[], &["seq"]);
        let (response, revoked) = launch_with_change(&ctx, &req, at, {
            let id = id.clone();
            move |conn| assert!(program_grants::revoke(conn, &id).unwrap())
        });
        if !revoked {
            assert_header(&output(&ctx, &req, &response));
            assert!(at >= 2, "both passes read registrations, saw {at}");
            break;
        }
        card(&response);
        assert_eq!(ctx.bash_background().try_health_counts().unwrap().running, 0);
        // The launch prepared for the revoked grant leaves no payload and no
        // token, only this round's card.
        let session = crate::bash_background::persistence::session_tasks_dir(
            &crate::bash_background::task_storage_dir(&ctx),
            req.session(),
        );
        let payloads = fs::read_dir(session).unwrap().filter_map(Result::ok);
        let payloads = payloads.filter(|entry| entry.file_type().unwrap().is_dir()).count();
        assert_eq!(payloads, at + 1);
        assert_eq!(ctx.escalation_grants().lock().len_for_test(), at + 1);
    }
}

#[test]
fn sandbox_escape_root_recorded_during_the_unlocked_check_is_a_write_bound() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    linked_worktree(&project, &base.join("linked"));
    let tool = tool_copy(&base, "/usr/bin/true", "saved-tool");
    let tools = tool.parent().unwrap().to_path_buf();
    let req = request(&format!("'{}'", tool.display()));
    let forget = || {
        ctx.db().unwrap().lock().unwrap().execute("DELETE FROM standing_roots", []).unwrap();
    };
    for saved in [false, true] {
        if saved {
            grant_paths(&ctx, &project, std::slice::from_ref(&tool));
        }
        for at in 0.. {
            forget();
            let (response, recorded) = launch_with_change(&ctx, &req, at, {
                let tools = tools.clone();
                move |conn| record_root(conn, &tools)
            });
            if !recorded {
                assert!(at >= 2, "both passes read registrations, saw {at}");
                if saved {
                    assert_header(&output(&ctx, &req, &response));
                } else {
                    let offer = make_program_offer(&ctx, &card(&response)).unwrap();
                    assert_eq!(offer.member.programs, [tool.to_str().unwrap()]);
                }
                break;
            }
            let id = card(&response);
            assert!(make_program_offer(&ctx, &id).is_none(), "read {at}");
        }
    }
}

#[test]
fn sandbox_escape_card_offer_survives_an_unrelated_change_but_not_constant_ones() {
    let (_dir, base, project, ctx, _reader) = drained_project();
    linked_worktree(&project, &base.join("linked"));
    let req = request("seq 2");
    let elsewhere = base.join("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    // Nothing is saved, so the first read belongs to the saved-program check
    // and a later one to the card.
    for at in 0.. {
        let (response, recorded) = launch_with_change(&ctx, &req, at, {
            let root = elsewhere.join(at.to_string());
            move |conn| record_root(conn, &root)
        });
        assert!(make_program_offer(&ctx, &card(&response)).is_some(), "read {at}");
        if !recorded {
            assert!(at >= 2, "the check and the card read registrations, saw {at}");
            break;
        }
    }

    let db = ctx.db().unwrap();
    let next = Cell::new(0);
    let response = registration_reads::with_observer(
        move |_| {
            next.set(next.get() + 1);
            let root = elsewhere.join(format!("busy-{}", next.get()));
            assert!(as_other_user(&db, move |conn| record_root(conn, &root)));
        },
        || launch(&req, &ctx),
    );
    assert!(make_program_offer(&ctx, &card(&response)).is_none());
}

/// How the revoke reader stops vouching for saved programs during a check.
#[derive(Clone, Copy, Debug, PartialEq)]
enum GateLoss {
    /// A withdrawal is published but stays unapplied.
    RevokePending,
    /// The reader thread ended.
    ReaderGone,
    /// The connection dropped and nothing drains it again.
    Disconnected,
    /// The connection dropped, and the next one finds nothing to apply.
    DrainsClean,
    /// The connection dropped, and the next one applies a withdrawal.
    DrainsRevoke,
}

type RevokeGate = Arc<aft_engine::late_result_bus::grant_revokes::Gate>;

impl GateLoss {
    const ALL: [Self; 5] = [
        Self::RevokePending,
        Self::ReaderGone,
        Self::Disconnected,
        Self::DrainsClean,
        Self::DrainsRevoke,
    ];

    fn happen<R>(self, gate: &RevokeGate, reader: &std::sync::Mutex<Option<R>>) {
        match self {
            Self::RevokePending => gate.leave_revoke_pending_for_test(),
            Self::ReaderGone => drop(reader.lock().unwrap().take()),
            Self::Disconnected | Self::DrainsClean | Self::DrainsRevoke => {
                gate.end_session_for_test()
            }
        }
        assert!(!gate.programs_ready());
    }

    /// The next connection's drain, if there is one: late enough that the
    /// check first sees the reader gone, well inside its two-second wait.
    fn recover(self, gate: &RevokeGate, db: &DbMutex, id: &str) {
        if matches!(self, Self::DrainsClean | Self::DrainsRevoke) {
            std::thread::sleep(Duration::from_millis(300));
            if self == Self::DrainsRevoke {
                program_grants::revoke(&db.lock().unwrap(), id).unwrap();
            }
            gate.drain_for_test();
        }
    }

    /// Only a drain that leaves the programs saved lets the launch go ahead.
    fn check(self, ctx: &AppContext, req: &RawRequest, response: &Response) {
        if self == Self::DrainsClean {
            assert_header(&output(ctx, req, response));
        } else {
            assert!(!response.success, "{self:?}: launched on the old proof");
            card(response);
            assert_eq!(ctx.bash_background().try_health_counts().unwrap().running, 0);
        }
    }
}

#[test]
fn sandbox_escape_revoke_reader_lost_during_a_registration_read_stops_the_old_proof() {
    for loss in GateLoss::ALL {
        let (_dir, base, project, ctx, reader) = drained_project();
        drop(reader);
        linked_worktree(&project, &base.join("linked"));
        let gate = ctx.app().grant_revoke_gate().clone();
        let req = request("seq 2");
        // Lose the reader at each read in turn, across both passes.
        for at in 0.. {
            let reader = std::sync::Mutex::new(Some(gate.start_for_test()));
            gate.drain_for_test();
            let id = grant(&ctx, &project, &[], &["seq"]);
            let seen = Rc::new(Cell::new(0));
            let recovery = Rc::new(RefCell::new(None));
            let response = {
                let (gate, db, id) = (gate.clone(), ctx.db().unwrap(), id.clone());
                let (seen, recovery) = (seen.clone(), recovery.clone());
                registration_reads::with_observer(
                    move |_| {
                        if seen.replace(seen.get() + 1) == at {
                            loss.happen(&gate, &reader);
                            let (gate, db, id) = (gate.clone(), db.clone(), id.clone());
                            *recovery.borrow_mut() =
                                Some(std::thread::spawn(move || loss.recover(&gate, &db, &id)));
                        }
                    },
                    || launch(&req, &ctx),
                )
            };
            if let Some(recovery) = recovery.borrow_mut().take() {
                recovery.join().unwrap();
            }
            if seen.get() <= at {
                assert_header(&output(&ctx, &req, &response));
                assert!(at >= 2, "both passes read registrations, saw {at}");
                break;
            }
            loss.check(&ctx, &req, &response);
            program_grants::revoke(&ctx.db().unwrap().lock().unwrap(), &id).unwrap();
        }
    }
}

/// The reader can also go away after the last filesystem read, while the
/// launch waits for the database to bind. Only the readiness check made under
/// the lock sees that.
#[test]
fn sandbox_escape_revoke_reader_lost_while_a_launch_waits_to_bind_stops_the_old_proof() {
    for loss in GateLoss::ALL {
        let (_dir, base, project, ctx, reader) = drained_project();
        linked_worktree(&project, &base.join("linked"));
        let gate = ctx.app().grant_revoke_gate().clone();
        let id = grant(&ctx, &project, &[], &["seq"]);
        let mut req = request("seq 2");
        let reads = Rc::new(Cell::new(0));
        let response = {
            let reads = reads.clone();
            registration_reads::with_observer(
                move |_| reads.set(reads.get() + 1),
                || launch(&req, &ctx),
            )
        };
        assert_header(&output(&ctx, &req, &response));
        let last = reads.replace(0) - 1;

        // A new session starts without payloads, so the first manifest there
        // is the one this launch writes once its last read is behind it.
        req.session_id = Some("waits-to-bind".into());
        let session = crate::bash_background::persistence::session_tasks_dir(
            &crate::bash_background::task_storage_dir(&ctx),
            req.session(),
        );
        let reader = Arc::new(std::sync::Mutex::new(Some(reader)));
        let holder = Rc::new(RefCell::new(None));
        let response = {
            let (db, holder) = (ctx.db().unwrap(), holder.clone());
            registration_reads::with_observer(
                move |_| {
                    if reads.replace(reads.get() + 1) != last {
                        return;
                    }
                    let (gate, db, id) = (gate.clone(), db.clone(), id.clone());
                    let (reader, session) = (reader.clone(), session.clone());
                    let (locked, holding) = std::sync::mpsc::channel();
                    *holder.borrow_mut() = Some(std::thread::spawn(move || {
                        let conn = db.lock().unwrap();
                        locked.send(()).unwrap();
                        let deadline = Instant::now() + Duration::from_secs(10);
                        while !payload_written(&session) {
                            assert!(Instant::now() < deadline, "no payload was written");
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        loss.happen(&gate, &reader);
                        drop(conn);
                        loss.recover(&gate, &db, &id);
                    }));
                    holding.recv().unwrap();
                },
                || launch(&req, &ctx),
            )
        };
        holder.borrow_mut().take().unwrap().join().unwrap();
        loss.check(&ctx, &req, &response);
    }
}

fn payload_written(session: &Path) -> bool {
    use crate::bash_background::persistence::MANIFEST_FILE;
    fs::read_dir(session).is_ok_and(|tasks| {
        tasks
            .filter_map(Result::ok)
            .any(|task| task.path().join("control").join(MANIFEST_FILE).is_file())
    })
}

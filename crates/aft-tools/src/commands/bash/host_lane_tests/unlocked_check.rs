use super::*;
use crate::db::DbMutex;
use crate::sandbox_spawn::sandbox_escape::{make_program_offer, registration_reads};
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

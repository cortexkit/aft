use super::*;
use crate::local_secret::program_door::ProgramIdentity;
use aft_db::db::{self, access_grant_rows::Revoke, door_grants::NewGrant};
use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::sync::{mpsc, Arc};
use std::time::Duration;

struct Fixture {
    dir: tempfile::TempDir,
    db: DbMutex,
    gate: Arc<Gate>,
    project: ProjectLookup,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let db = DbMutex::new(db::open(&dir.path().join("aft.db")).unwrap());
        Self {
            dir,
            db,
            gate: Arc::default(),
            project: ProjectLookup::Standalone,
        }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn grants(&self) -> SavedDoorGrants<'_> {
        SavedDoorGrants {
            db: &self.db,
            revoke_gate: &self.gate,
            project_root: self.path(),
            project: &self.project,
        }
    }

    fn save(&self, pin: &Pin) -> String {
        door_grants::insert(
            &self.db.lock().unwrap(),
            &NewGrant {
                project_root: self.path(),
                project_id: None,
                worktrees: &[],
                found_path: &self.path().join(&pin.name),
                pin,
                card_ref: "el_door",
            },
        )
        .unwrap()
    }
}

fn pin(name: &str, path: &Path) -> Pin {
    let exe = ProgramIdentity::inspect(path).unwrap();
    Pin {
        name: name.into(),
        resolved_path: exe.resolved_path,
        sha256: exe.sha256,
        file: exe.file,
    }
}

fn executable(path: &Path, contents: &str) {
    fs::write(path, contents).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn saved_door_grants_compare_current_content_but_not_across_names() {
    let f = Fixture::new();
    let _reader = f.gate.start_for_test();
    f.gate.drain_for_test();
    let file = f.path().join("launcher");
    let found = f.path().join("vercel");
    let alias = f.path().join("alias");
    let original = "#!/bin/sh\nexit 0\n";
    executable(&file, original);
    symlink(&file, &found).unwrap();
    symlink(&file, &alias).unwrap();
    let approved = pin("vercel", &found);
    f.save(&approved);

    let check = |pin: &Pin| f.grants().handoff_if_covered(pin, (), |()| ());
    assert_eq!(check(&pin("vercel", &found)), Ok(()));
    assert_eq!(check(&pin("alias", &alias)), Err((Coverage::None, ())));
    let updated = f.path().join("new-launcher");
    executable(&updated, "#!/bin/sh\nexit 1\n");
    fs::rename(&updated, &file).unwrap();
    assert_eq!(check(&pin("vercel", &found)), Err((Coverage::Changed, ())));
    executable(&file, original);
    let restored = pin("vercel", &found);
    assert_ne!(restored.file, approved.file);
    assert_eq!(check(&restored), Ok(()));
}

#[test]
fn saved_door_grants_hold_both_gates_and_recheck_waiting_starts_after_revoke() {
    let f = Fixture::new();
    let _reader = f.gate.start_for_test();
    f.gate.drain_for_test();
    let file = f.path().join("vercel");
    executable(&file, "#!/bin/sh\nexit 0\n");
    let pin = pin("vercel", &file);
    let id = f.save(&pin);

    std::thread::scope(|scope| {
        let (queued, waiting) = mpsc::channel();
        let (front, dequeue) = mpsc::channel();
        let fixture = &f;
        let decision_pin = &pin;
        let queued_start = scope.spawn(move || {
            queued.send(()).unwrap();
            dequeue.recv_timeout(Duration::from_secs(5)).unwrap();
            fixture
                .grants()
                .handoff_if_covered(decision_pin, 2, |_| -> () {
                    panic!("queued start used revoked approval")
                })
        });
        waiting.recv_timeout(Duration::from_secs(5)).unwrap();

        let first = f.grants().handoff_if_covered(&pin, 1, |start| {
            assert!(matches!(
                f.db.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
            assert!(f.gate.program_handoff_holds_gate_for_test());
            start
        });
        assert_eq!(first, Ok(1));
        let (result, compaction) =
            door_grants::revoke_committed(&f.db.lock().unwrap(), &id).unwrap();
        assert!(matches!(result, Revoke::Revoked(())));
        db::store_journal::finish_revocation(compaction);
        front.send(()).unwrap();
        assert_eq!(queued_start.join().unwrap(), Err((Coverage::None, 2)));
        assert_eq!(
            f.grants().handoff_if_covered(&pin, 3, |_| -> () {
                panic!("later start used revoked approval")
            }),
            Err((Coverage::None, 3))
        );
    });
}

#[test]
fn saved_door_grants_do_not_handoff_after_reader_disconnects() {
    let f = Fixture::new();
    let reader = f.gate.start_for_test();
    f.gate.drain_for_test();
    let file = f.path().join("vercel");
    executable(&file, "#!/bin/sh\nexit 0\n");
    let pin = pin("vercel", &file);
    f.save(&pin);
    f.gate.end_session_for_test();
    drop(reader);
    assert_eq!(
        f.grants().handoff_if_covered(&pin, (), |()| -> () {
            panic!("launch with no live revoke reader")
        }),
        Err((Coverage::None, ()))
    );
}

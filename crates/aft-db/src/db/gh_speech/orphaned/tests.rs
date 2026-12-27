use super::*;
use serde_json::{json, Value};
use subc_protocol::scope::{ScopeKind, ScopeStamp};

const DAY: i64 = 86_400_000;
const NOW: i64 = 400 * DAY;
const OLD: i64 = NOW - 2 * DAY;
const TASK: &str = "bash-1234567890abcdef";

fn open(root: &Path) -> DbMutex {
    DbMutex::new(crate::db::open(&root.join("aft.db")).unwrap())
}

fn authority(db: &DbMutex, phase: &str, session: &str, seal: Option<Value>) {
    authority_for_harness(db, phase, "pi", session, seal);
}

fn authority_for_harness(
    db: &DbMutex,
    phase: &str,
    harness: &str,
    session: &str,
    seal: Option<Value>,
) {
    let stamp = ScopeStamp::new(
        subc_protocol::Principal::Reserved {
            module_id: "prefrontal-core".into(),
        },
        "head",
        7,
        ScopeKind::Head,
    );
    let record = json!({
        "incarnation": session,
        "minting_run": "old-run",
        "harness": harness,
        "session_id": session,
        "task_id": TASK,
        "project_root": "/project",
        "launch": {"authority": stamp, "run": null, "origin": null, "head_origin": null},
        "policy": null,
        "bindings": {},
        "seal": seal,
        "ineligible_reason": null,
    });
    let record = record.to_string();
    db.lock().unwrap().execute(
        "INSERT INTO gh_speech_authorities(incarnation, minting_run, harness, session_id, task_id, record_json, record_digest, phase)
         VALUES (?1, 'old-run', ?6, ?1, ?2, ?3, ?4, ?5)",
        params![session, TASK, record, blake3::hash(record.as_bytes()).as_bytes().as_slice(), phase, harness],
    ).unwrap();
}

fn bash_task(db: &DbMutex, harness: &str, session: &str, status: &str, at: Option<i64>) {
    let record = json!({
        "schema_version": crate::persisted_format::BASH_TASK_SCHEMA_VERSION,
        "harness": harness,
        "session_id": session,
        "task_id": TASK,
        "status": status,
        "started_at": OLD - DAY,
        "finished_at": at,
    });
    db.lock().unwrap().execute(
        "INSERT INTO bash_tasks(harness, session_id, task_id, project_key, command, cwd, status, started_at, completed_at, metadata)
         VALUES (?1, ?2, ?3, 'project', 'command', '/project', ?4, ?5, ?6, ?7)",
        params![harness, session, TASK, status, OLD - DAY, at, record.to_string()],
    ).unwrap();
}

fn seal(pid: u32, at: i64, birth: String) -> Value {
    json!({"child_pid": pid, "child_start_time_ms": at, "birth_identity": birth})
}

fn reused_pid(at: i64) -> Value {
    seal(
        std::process::id(),
        at,
        format!("{}:old-boot:1", std::env::consts::OS),
    )
}

fn batch(db: &DbMutex, root: &Path) {
    run_batch(db, root, &mut 0, NOW, NOW - DAY, 16).unwrap();
}

fn phase(db: &DbMutex, session: &str) -> Option<String> {
    db.lock()
        .unwrap()
        .query_row(
            "SELECT phase FROM gh_speech_authorities WHERE incarnation = ?1",
            [session],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
}

fn assert_retired(db: &DbMutex, session: &str) {
    assert_eq!(phase(db, session).as_deref(), Some("revoked"));
    let (generation, revoked_at): (i64, i64) = db.lock().unwrap().query_row(
        "SELECT generation, recorded_at_ms FROM gh_speech_authorities JOIN gh_speech_task_revocations USING (incarnation)
         WHERE incarnation = ?1",
        [session],
        |row| Ok((row.get(0)?, row.get(1)?)),
    ).unwrap();
    assert_eq!((generation, revoked_at), (1, NOW));
}

#[test]
fn ended_command_is_revoked_then_deleted_by_the_existing_sweep() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    authority(&db, "active", "ended", None);
    bash_task(&db, "pi", "ended", "completed", Some(OLD));
    authority(&db, "candidate", "recent", None);
    bash_task(&db, "pi", "recent", "completed", Some(NOW - DAY));

    batch(&db, root.path());

    assert_retired(&db, "ended");
    assert_eq!(phase(&db, "recent").as_deref(), Some("candidate"));
    let mut progress = super::super::retention::Progress::new();
    let mut sweep = |now| {
        super::super::retention::tick(
            &db,
            &mut progress,
            now,
            std::time::Duration::from_secs(5),
            16,
        )
        .unwrap()
    };
    assert_eq!(sweep(NOW).deleted, 0);
    assert_eq!(sweep(NOW + DAY).deleted, 1);
    assert_eq!(phase(&db, "ended"), None);
}

#[test]
fn missing_command_with_an_old_seal_and_no_bundle_is_revoked() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    authority(&db, "active", "missing", Some(reused_pid(OLD)));
    authority(&db, "candidate", "recent", Some(reused_pid(NOW - DAY)));
    authority(&db, "candidate", "unsealed", None);

    batch(&db, root.path());

    assert_retired(&db, "missing");
    assert_eq!(phase(&db, "recent").as_deref(), Some("candidate"));
    assert_eq!(phase(&db, "unsealed").as_deref(), Some("candidate"));
}

#[test]
fn runner_and_its_opencode2_alias_keep_legacy_bundles_but_revoke_when_both_layouts_are_absent() {
    for harness in ["runner", "opencode2"] {
        let root = tempfile::tempdir().unwrap();
        let db = open(root.path());
        for session in ["abc", "no-bundle"] {
            authority_for_harness(&db, "active", harness, session, Some(reused_pid(OLD)));
        }
        // The legacy runner layout for session `abc` uses its SHA-256 prefix.
        let session = root.path().join("runner/bash-tasks/ba7816bf8f01cfea");
        fs::create_dir_all(session.join(TASK)).unwrap();

        batch(&db, root.path());

        assert_eq!(phase(&db, "abc").as_deref(), Some("active"), "{harness}");
        assert_retired(&db, "no-bundle");
    }
}

#[test]
fn missing_command_with_an_unrecognized_harness_is_kept() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    authority_for_harness(
        &db,
        "active",
        "unknown-harness",
        "unknown",
        Some(reused_pid(OLD)),
    );

    batch(&db, root.path());

    assert_eq!(phase(&db, "unknown").as_deref(), Some("active"));
}

#[test]
fn running_and_remote_unknown_commands_are_kept() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    for (session, status, at) in [
        ("running", "running", None),
        ("remote", "fate_unknown", Some(OLD)),
    ] {
        authority(&db, "candidate", session, Some(reused_pid(OLD)));
        bash_task(&db, "pi", session, status, at);
    }

    batch(&db, root.path());

    assert_eq!(phase(&db, "running").as_deref(), Some("candidate"));
    assert_eq!(phase(&db, "remote").as_deref(), Some("candidate"));
}

#[test]
fn a_live_process_keeps_its_ticket_after_reopening_the_database_even_without_a_mirror() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    let pid = std::process::id();
    let birth = aft_base::fs_lock::speech_process_identity(pid).unwrap();
    authority(&db, "active", "survivor", Some(seal(pid, OLD, birth)));
    drop(db);

    let reopened = open(root.path());
    batch(&reopened, root.path());

    assert_eq!(phase(&reopened, "survivor").as_deref(), Some("active"));
}

#[test]
fn same_task_id_in_another_session_or_harness_cannot_supply_an_outcome() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    authority(&db, "active", "ended", None);
    authority(&db, "active", "running", None);
    bash_task(&db, "pi", "ended", "completed", Some(OLD));
    bash_task(&db, "pi", "running", "running", None);
    bash_task(&db, "opencode", "running", "completed", Some(OLD));

    batch(&db, root.path());

    assert_retired(&db, "ended");
    assert_eq!(phase(&db, "running").as_deref(), Some("active"));
}

#[test]
fn unreadable_record_and_uncertain_storage_are_left_alone() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    authority(&db, "active", "bad-authority", None);
    bash_task(&db, "pi", "bad-authority", "completed", Some(OLD));
    authority(&db, "active", "bad-command", None);
    bash_task(&db, "pi", "bad-command", "completed", Some(OLD));
    authority(&db, "active", "no-storage", Some(reused_pid(OLD)));
    db.lock().unwrap().execute_batch(
        "UPDATE gh_speech_authorities SET record_json = 'not JSON' WHERE incarnation = 'bad-authority';
         UPDATE bash_tasks SET metadata = 'not JSON' WHERE session_id = 'bad-command'",
    ).unwrap();

    batch(&db, &root.path().join("vanished-storage"));

    for session in ["bad-authority", "bad-command", "no-storage"] {
        assert_eq!(phase(&db, session).as_deref(), Some("active"), "{session}");
    }
}

#[test]
fn a_missing_row_cannot_bypass_a_legacy_bundle_or_an_io_error() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    authority(&db, "active", "abc", Some(reused_pid(OLD)));
    authority(&db, "active", "no-dir", Some(reused_pid(OLD)));
    // SHA-256 prefix of the session `abc`, matching the on-disk layout.
    let session = root.path().join("pi/bash-tasks/ba7816bf8f01cfea");
    fs::create_dir_all(&session).unwrap();
    fs::write(session.join(format!("{TASK}.json")), b"not JSON").unwrap();
    fs::write(root.path().join("bash-tasks"), b"not a directory").unwrap();

    batch(&db, root.path());
    assert_eq!(phase(&db, "no-dir").as_deref(), Some("active"));
    fs::remove_file(root.path().join("bash-tasks")).unwrap();
    batch(&db, root.path());

    assert_eq!(phase(&db, "abc").as_deref(), Some("active"));
    assert_retired(&db, "no-dir");
}

#[test]
fn one_batch_counts_ineligible_rows_against_its_page_limit() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    authority(&db, "active", "running", None);
    bash_task(&db, "pi", "running", "running", None);
    for session in ["first", "second", "third"] {
        authority(&db, "active", session, Some(reused_pid(OLD)));
    }
    let mut cursor = 0;

    run_batch(&db, root.path(), &mut cursor, NOW, NOW - DAY, 2).unwrap();

    assert_eq!(cursor, 2);
    assert_retired(&db, "first");
    assert_eq!(phase(&db, "second").as_deref(), Some("active"));
    assert_eq!(phase(&db, "third").as_deref(), Some("active"));

    run_batch(&db, root.path(), &mut cursor, NOW, NOW - DAY, 2).unwrap();
    assert_retired(&db, "second");
    assert_retired(&db, "third");
}

#[test]
fn a_reappearing_task_or_updated_authority_is_not_revoked() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    for session in ["new-task", "new-generation"] {
        authority(&db, "active", session, Some(reused_pid(OLD)));
    }
    let page = db
        .lock()
        .unwrap()
        .prepare(PAGE)
        .unwrap()
        .query_map(params![0, 2, NOW - DAY], candidate)
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(page.iter().all(|c| eligible(c, root.path(), NOW - DAY)));

    bash_task(&db, "pi", "new-task", "running", None);
    let mut conn = db.lock().unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "UPDATE gh_speech_authorities SET generation = 1 WHERE incarnation = 'new-generation'",
        [],
    )
    .unwrap();
    for c in &page {
        retire(&tx, c, NOW).unwrap();
    }
    tx.commit().unwrap();
    drop(conn);

    assert_eq!(phase(&db, "new-task").as_deref(), Some("active"));
    assert_eq!(phase(&db, "new-generation").as_deref(), Some("active"));
}

#[test]
fn revocation_requires_durable_commit_settings_and_restores_the_shared_settings() {
    let root = tempfile::tempdir().unwrap();
    let db = open(root.path());
    let conn = db.lock().unwrap();
    let synchronous = |conn: &Connection| {
        conn.pragma_query_value(None, "synchronous", |row| row.get::<_, i64>(0))
            .unwrap()
    };
    let before = synchronous(&conn);

    let result = durable_revocation(&conn, |tx| {
        assert_eq!(synchronous(tx), 2);
        Err(rusqlite::Error::InvalidQuery)
    });

    assert!(matches!(result, Err(rusqlite::Error::InvalidQuery)));
    assert_eq!(synchronous(&conn), before);
}

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::Digest;
use subc_protocol::scope::{ScopeAttributes, ScopeKind, ScopeStamp, ScopeStatus};
use subc_protocol::session::ModuleControlResponseToModule;

use crate::gh_shim_speech::model::Binding;
use crate::gh_shim_speech::scope::{validate_scope_identity, Answer};
use crate::gh_shim_speech::ScopeRole;

use super::*;

#[test]
fn speech_sqlite_sync_pragmas() {
    let (_dir, store, _) = fixture();
    let conn = store.connect().unwrap();
    let macos = i64::from(cfg!(target_os = "macos"));
    for (pragma, expected) in [
        ("checkpoint_fullfsync", macos),
        ("fullfsync", macos),
        ("synchronous", 2), // FULL
    ] {
        let actual: i64 = conn
            .pragma_query_value(None, pragma, |row| row.get(0))
            .unwrap();
        assert_eq!(actual, expected, "{pragma}");
    }
}

fn saved_text(store: &Store, incarnation: &str) -> (String, Vec<u8>) {
    store
        .connect()
        .unwrap()
        .query_row(
            "SELECT record_json,record_digest FROM gh_speech_authorities WHERE incarnation=?1",
            [incarnation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap()
}

/// Save `record` as AFT versions did that kept the command list inside it.
fn keep_list_inside(store: &Store, record: &AuthorityRecord) {
    let (text, digest) = encoded(record).unwrap();
    let changed = store
        .connect()
        .unwrap()
        .execute(
            "UPDATE gh_speech_authorities SET record_json=?2,record_digest=?3 WHERE incarnation=?1",
            params![record.incarnation, text, digest],
        )
        .unwrap();
    assert_eq!(changed, 1);
}

fn command_lists(store: &Store) -> i64 {
    store
        .connect()
        .unwrap()
        .query_row("SELECT COUNT(*) FROM gh_speech_command_lists", [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// Prepare and send one write of `record` through the last check.
fn send(store: &Store, record: &AuthorityRecord, nonce: &str) -> Result<(), String> {
    let conn = store.connect().unwrap();
    let generation = conn
        .query_row(
            "SELECT generation FROM gh_speech_authorities WHERE incarnation=?1",
            [&record.incarnation],
            |row| row.get(0),
        )
        .unwrap();
    store
        .prepare_request(nonce, &record.incarnation, &[3; 32], "expect")
        .unwrap();
    let sent = AtomicBool::new(false);
    let result = store.final_gate(
        &record.incarnation,
        nonce,
        generation,
        &crate::gh_shim::command_list::snapshot(),
        || {
            sent.store(true, Ordering::SeqCst);
            Ok(())
        },
    );
    assert_eq!(sent.load(Ordering::SeqCst), result.is_ok());
    match result {
        Ok(()) => Ok(()),
        Err(GateError::BeforeSend(refusal)) => Err(refusal.reason),
        Err(GateError::AfterSend) => panic!("nothing failed after the send"),
    }
}

/// A saved record is byte for byte the older form, except that the bytes of
/// the command list are left out, and it reads as the same record.
#[test]
fn speech_authority_row_matches_legacy_write_bytes_without_the_list() {
    let (_dir, store, record) = fixture();
    store.capture(&record).unwrap();
    let (text, digest) = saved_text(&store, &record.incarnation);
    let mut without_list = record.clone();
    without_list.policy.as_mut().unwrap().signed_envelope = Vec::new();
    assert_eq!(text, serde_json::to_string(&without_list).unwrap());
    assert_eq!(digest, blake3::hash(text.as_bytes()).as_bytes());
    assert_eq!(store.get(&record.incarnation).unwrap().record, record);

    // An older AFT decodes the row. Before a send it checks the list's bytes
    // as below, so it refuses the write.
    let read: AuthorityRecord = serde_json::from_str(&text).unwrap();
    assert!(!policy_bytes_valid(&read.policy.unwrap()));
}

/// Records saved with the list inside need no stored one.
#[test]
fn a_record_with_the_list_inside_stays_valid() {
    let (_dir, store, record) = fixture();
    let active = activate(&store, &record);
    keep_list_inside(&store, &active.record);
    let conn = store.connect().unwrap();
    conn.execute("DELETE FROM gh_speech_command_lists", [])
        .unwrap();
    assert_eq!(
        store.get(&record.incarnation).unwrap().record,
        active.record
    );
    send(&store, &record, "inside").unwrap();
    assert_eq!(command_lists(&store), 0);
}

#[test]
fn two_records_name_one_stored_list_and_neither_loses_it_to_the_other() {
    let (_dir, store, first) = fixture();
    let mut second = first.clone();
    second.incarnation = "inc-b".into();
    second.task_id = "bash-second".into();
    activate(&store, &first);
    store.capture(&second).unwrap();
    store
        .seal(
            &second.incarnation,
            &ExecutionSeal {
                child_pid: 124,
                child_start_time_ms: 456,
                birth_identity: "second".into(),
            },
        )
        .unwrap();
    store
        .activate(&second.incarnation, &[8; 32], &second.minting_run)
        .unwrap();
    assert_eq!(command_lists(&store), 1);
    for record in [&first, &second] {
        assert!(saved_text(&store, &record.incarnation).0.len() < 4 * 1024);
        assert_eq!(
            store.get(&record.incarnation).unwrap().record.policy,
            record.policy
        );
        send(&store, record, &record.incarnation).unwrap();
    }
    store.revoke(&first.incarnation, "terminal").unwrap();
    assert_eq!(send(&store, &first, "revoked").unwrap_err(), "revoked");
    send(&store, &second, "still-active").unwrap();
}

/// The last check before a send reads the stored list itself. Without it, or
/// with other bytes under its digest, nothing is sent.
#[test]
fn a_missing_or_changed_stored_list_refuses_the_send() {
    for (damage, check) in [
        (
            "DELETE FROM gh_speech_command_lists",
            Some("command_list_missing"),
        ),
        (
            "UPDATE gh_speech_command_lists SET list=CAST(list || ' ' AS BLOB)",
            Some("command_list_digest_mismatch"),
        ),
        (
            "UPDATE gh_speech_command_lists SET list=x''",
            Some("command_list_digest_mismatch"),
        ),
        ("DROP TABLE gh_speech_command_lists", None),
    ] {
        let (_dir, store, record) = fixture();
        activate(&store, &record);
        send(&store, &record, "before").unwrap();
        store.connect().unwrap().execute_batch(damage).unwrap();
        assert_eq!(
            send(&store, &record, "after").unwrap_err(),
            "snapshot_invalid",
            "{damage}"
        );
        if let Some(check) = check {
            crate::gh_shim_speech::tests::assert_snapshot_warning(
                || store.get(&record.incarnation).unwrap_err(),
                "db::gh_speech::load",
                check,
                serde_json::json!({"incarnation": record.incarnation}),
            );
        }
        // Withdrawing the permission needs no list.
        store.revoke(&record.incarnation, "terminal").unwrap();
        assert_eq!(
            store.get(&record.incarnation).unwrap_err().reason,
            "revoked"
        );
    }
}

/// Damage to the stored list must not stop commands that start later: they
/// keep their list inside their own record.
#[test]
fn a_record_saved_beside_a_damaged_list_keeps_its_own() {
    let (_dir, store, record) = fixture();
    let policy = record.policy.as_ref().unwrap();
    store
        .connect()
        .unwrap()
        .execute(
            "INSERT INTO gh_speech_command_lists(digest,list,stored_at_ms) VALUES(?1,x'00',1)",
            [&policy.digest],
        )
        .unwrap();
    activate(&store, &record);
    let (text, _) = saved_text(&store, &record.incarnation);
    let saved: AuthorityRecord = serde_json::from_str(&text).unwrap();
    assert_eq!(&saved.policy.unwrap(), policy);
    send(&store, &record, "own-list").unwrap();
}

#[test]
fn database_error_warning_does_not_include_raw_error_values() {
    crate::gh_shim_speech::tests::assert_snapshot_warning(
        || {
            db_error(rusqlite::Error::InvalidParameterName(
                "secret-parameter".into(),
            ))
        },
        "db::gh_speech::db_error",
        "database_operation",
        serde_json::json!({"sqlite_code": "None"}),
    );
}

#[test]
fn authority_refresh_accepts_only_exact_foreground_seal_and_activation_steps() {
    let (_dir, store, record) = fixture();
    store.capture(&record).unwrap();
    let initial = store.get(&record.incarnation).unwrap();
    store
        .seal(
            &record.incarnation,
            &ExecutionSeal {
                child_pid: 123,
                child_start_time_ms: 456,
                birth_identity: "child".into(),
            },
        )
        .unwrap();
    let sealed = store
        .revalidate_authority(&initial, &[7; 32], true)
        .unwrap();
    assert_eq!(sealed.generation, initial.generation + 1);
    assert_eq!(
        store
            .revalidate_authority(&initial, &[7; 32], false)
            .unwrap_err()
            .reason,
        "snapshot_invalid"
    );
    store
        .activate(&record.incarnation, &[7; 32], &record.minting_run)
        .unwrap();
    assert_eq!(
        store
            .revalidate_authority(&initial, &[7; 32], true)
            .unwrap()
            .generation,
        initial.generation + 2
    );
    assert_eq!(
        store
            .revalidate_authority(&sealed, &[7; 32], true)
            .unwrap()
            .phase,
        "active"
    );
    assert_eq!(
        store
            .revalidate_authority(&sealed, &[8; 32], true)
            .unwrap_err()
            .reason,
        "snapshot_invalid"
    );
    let active = store.get(&record.incarnation).unwrap();
    let mut unsealed_active = active.clone();
    unsealed_active.record.seal = None;
    unsealed_active.generation -= 1;
    assert_eq!(
        store
            .revalidate_authority(&unsealed_active, &[7; 32], true)
            .unwrap_err()
            .reason,
        "snapshot_invalid",
        "sealing an already-active row is not a recognized lifecycle step",
    );
    store
        .connect()
        .unwrap()
        .execute(
            "UPDATE gh_speech_authorities SET generation=generation+1",
            [],
        )
        .unwrap();
    assert_eq!(
        store
            .revalidate_authority(&active, &[7; 32], true)
            .unwrap_err()
            .reason,
        "snapshot_invalid"
    );
}

fn stamp() -> ScopeStamp {
    ScopeStamp::new(
        subc_protocol::Principal::Reserved {
            module_id: "prefrontal-core".into(),
        },
        "original-head",
        7,
        ScopeKind::Head,
    )
    .with_attributes(
        ScopeAttributes::new()
            .with_agent_id(Some("agent-a".into()))
            .with_delegates(true),
    )
    .with_owner_authorized(true)
}

/// The list of commands of another AFT version.
fn other_list(bytes: &[u8]) -> PolicySnapshot {
    PolicySnapshot {
        digest: sha2::Sha256::digest(bytes).to_vec(),
        signed_envelope: bytes.to_vec(),
        ..crate::gh_shim::command_list::snapshot()
    }
}

fn record() -> AuthorityRecord {
    AuthorityRecord {
        incarnation: "inc-a".into(),
        minting_run: "run-a".into(),
        harness: "test".into(),
        session_id: "head-session".into(),
        task_id: "bash-original".into(),
        project_root: "/project".into(),
        launch: LaunchAuthority::classic(stamp(), None).unwrap(),
        policy: Some(crate::gh_shim::command_list::snapshot()),
        bindings: BTreeMap::from([(
            "owner/repo".into(),
            Binding {
                app_handle_id: "app-a".into(),
                repo_binding_generation: 1,
            },
        )]),
        seal: None,
        ineligible_reason: None,
    }
}

fn fixture() -> (tempfile::TempDir, Store, AuthorityRecord) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    drop(crate::db::open(&path).unwrap());
    (dir, Store::new(path), record())
}

/// The steps of a launch share the store's idle connection: they open none of
/// their own and leave a log below the threshold alone. The last close still
/// empties it.
#[test]
fn short_steps_reuse_one_connection_until_the_store_drops() {
    use crate::db::deferred_checkpoint::test_hooks;
    use crate::db::lifecycle::thread_counts::total_opens_on_this_thread;
    use crate::db::SqliteStore::AftDb;

    let (_dir, store, record) = fixture();
    let path = store.path().to_path_buf();
    let wal = path.with_extension("db-wal");
    let timeout = Duration::from_secs(10);
    assert!(test_hooks::wait_closed(&path, timeout));
    let checkpoints = test_hooks::checkpoints(&path);

    let opened = total_opens_on_this_thread(AftDb);
    let active = activate(&store, &record);
    for i in 0..64 {
        store
            .prepare_request(
                &format!("nonce-{i}"),
                &record.incarnation,
                &[3; 32],
                "expect",
            )
            .unwrap();
    }
    assert_eq!(
        store.find_digest(&[7; 32], "run-b").unwrap().generation,
        active.generation
    );
    assert_eq!(
        store
            .incarnation_for_task(&record.session_id, &record.task_id)
            .unwrap(),
        [record.incarnation.clone()]
    );
    store.revoke(&record.incarnation, "cancelled").unwrap();
    assert_eq!(total_opens_on_this_thread(AftDb) - opened, 1);
    assert_eq!(file_identity::open_connections(&path), 1);
    assert!(std::fs::metadata(&wal).unwrap().len() > 0);

    drop(store);
    assert!(test_hooks::wait_closed(&path, timeout));
    assert_eq!(test_hooks::checkpoints(&path), checkpoints);
    match std::fs::metadata(&wal) {
        Ok(metadata) => assert_eq!(metadata.len(), 0, "last close must truncate the WAL"),
        Err(error) => assert_eq!(error.kind(), std::io::ErrorKind::NotFound),
    }
}

/// A step never joins the transaction of a step that is still running, and
/// never waits for it: it gets a connection of its own.
#[test]
fn a_step_beside_a_running_step_gets_its_own_connection() {
    let (_dir, store, record) = fixture();
    let mut running = store.step(rows::BUSY_TIMEOUT).unwrap();
    assert!(matches!(running, StepConnection::Shared(_)));
    let tx = running
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute(
        "INSERT INTO gh_speech_task_revocations(incarnation,reason,recorded_at_ms) VALUES(?1,'cancelled',1)",
        [&record.incarnation],
    )
    .unwrap();

    let beside = store.step(rows::BUSY_TIMEOUT).unwrap();
    assert!(matches!(beside, StepConnection::Own(_)));
    check_not_revoked(&beside, &record.incarnation).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        check_not_revoked(&beside, &record.incarnation)
            .unwrap_err()
            .reason,
        "revoked"
    );
    drop(running);

    // A transaction left open is not continued by the next step either.
    let left = store.step(rows::BUSY_TIMEOUT).unwrap();
    left.execute_batch("BEGIN").unwrap();
    drop(left);
    assert!(matches!(
        store.step(rows::BUSY_TIMEOUT).unwrap(),
        StepConnection::Own(_)
    ));
}

/// Commits that grant or withdraw a permission reach the drive before they
/// return, whichever connection the store kept.
#[test]
fn a_kept_schema_connection_commits_durably() {
    let (_dir, store, _) = fixture();
    store.keep_schema_connection(crate::db::open(store.path()).unwrap());
    let conn = store.step(rows::BUSY_TIMEOUT).unwrap();
    assert!(matches!(conn, StepConnection::Shared(_)));
    let macos = i64::from(cfg!(target_os = "macos"));
    for (pragma, expected) in [
        ("fullfsync", macos),
        ("synchronous", 2), // FULL
        ("busy_timeout", 50),
    ] {
        let actual: i64 = conn
            .pragma_query_value(None, pragma, |row| row.get(0))
            .unwrap();
        assert_eq!(actual, expected, "{pragma}");
    }
}

#[cfg(unix)]
#[test]
fn a_replaced_database_is_not_reached_through_the_kept_connection() {
    let (dir, store, _) = fixture();
    drop(store.step(rows::BUSY_TIMEOUT).unwrap());
    assert!(store.idle_anchor().is_some());
    let aside = dir.path().join("aside.db");
    std::fs::rename(store.path(), &aside).unwrap();
    std::fs::write(store.path(), b"another file").unwrap();
    assert!(store.idle_anchor().is_none());
    std::fs::remove_file(store.path()).unwrap();
    assert!(store.idle_anchor().is_none());
    std::fs::rename(&aside, store.path()).unwrap();
    assert!(store.idle_anchor().is_some());
}

#[cfg(unix)]
#[test]
fn roots_sharing_a_database_add_one_anchor_to_the_resident_connection() {
    use crate::db::deferred_checkpoint::test_hooks;

    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().join("root");
    std::fs::create_dir(&root).unwrap();
    let path = root.join("aft.db");
    let resident = crate::db::open(&path).unwrap();
    let before = file_identity::open_connections(&path);
    assert_eq!(before, 1);

    let mut stores = Vec::new();
    for i in 0..4 {
        let alias = dir.path().join(format!("root-{i}"));
        std::os::unix::fs::symlink(&root, &alias).unwrap();
        let store = Store::new(alias.join("aft.db"));
        if i == 0 {
            store.keep_schema_connection(crate::db::open(store.path()).unwrap());
        }
        store.revoke("inc-a", "cancelled").unwrap();
        stores.push(store);
    }
    let after = file_identity::open_connections(&path);
    assert_eq!(after, before + 1, "all roots must share one anchor");
    eprintln!("aft.db connections for four roots: {before} resident, {after} with speech");

    let seen = test_hooks::finished(&path);
    drop(stores);
    assert!(test_hooks::wait_finished_after(
        &path,
        seen,
        Duration::from_secs(10)
    ));
    assert_eq!(file_identity::open_connections(&path), before);
    drop(resident);
}

fn activate(store: &Store, record: &AuthorityRecord) -> StoredAuthority {
    store.capture(record).unwrap();
    store
        .seal(
            &record.incarnation,
            &ExecutionSeal {
                child_pid: 123,
                child_start_time_ms: 456,
                birth_identity: "sealed-os-instance".into(),
            },
        )
        .unwrap();
    store
        .activate(&record.incarnation, &[7; 32], &record.minting_run)
        .unwrap();
    store.get(&record.incarnation).unwrap()
}

fn end(scope: &ScopeStamp) -> ValidatedEnd {
    let reply = ModuleControlResponseToModule::ScopeDescribe {
        status: ScopeStatus::Ended,
        scope_epoch: Some(scope.scope_epoch),
        daemon_incarnation: "daemon-a".into(),
        owner_synced: true,
        owner_configured: true,
        scope: None,
    };
    match validate_scope_identity(
        scope,
        ScopeRole::Authority,
        &reply,
        "control-a",
        "control-a",
        0,
    )
    .unwrap()
    {
        Answer::Ended(proof) => proof,
        _ => panic!("expected definitive end evidence"),
    }
}

#[test]
fn speech_connection_is_full_durable_and_busy_wait_is_short() {
    let (_dir, store, _) = fixture();
    let conn = store.connect().unwrap();
    assert_eq!(
        conn.pragma_query_value(None, "synchronous", |row| row.get::<_, u32>(0))
            .unwrap(),
        2
    );
    assert_eq!(
        conn.pragma_query_value(None, "busy_timeout", |row| row.get::<_, u32>(0))
            .unwrap(),
        50
    );
}

#[test]
fn candidate_revocation_prevents_seal_activation_and_promotion_without_a_digest() {
    let (_dir, store, record) = fixture();
    store.capture(&record).unwrap();
    store.revoke(&record.incarnation, "cancelled").unwrap();
    assert_eq!(
        store
            .seal(
                &record.incarnation,
                &ExecutionSeal {
                    child_pid: 1,
                    child_start_time_ms: 2,
                    birth_identity: "birth".into()
                }
            )
            .unwrap_err()
            .reason,
        "revoked"
    );
    assert_eq!(
        store
            .activate(&record.incarnation, &[9; 32], "run-a")
            .unwrap_err()
            .reason,
        "revoked"
    );
    let conn = store.connect().unwrap();
    let digest: Option<Vec<u8>> = conn
        .query_row(
            "SELECT ticket_digest FROM gh_speech_authorities WHERE incarnation='inc-a'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(digest, None);
}

#[test]
fn restarted_seal_reports_committed_revocation_under_a_write_lock() {
    let (_dir, store, record) = fixture();
    let mut writer = store.connect().unwrap();
    store.capture(&record).unwrap();
    store.revoke(&record.incarnation, "cancelled").unwrap();

    let write_tx = writer
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let restarted = Store::new(store.path());
    let error = restarted
        .seal(
            &record.incarnation,
            &ExecutionSeal {
                child_pid: 1,
                child_start_time_ms: 2,
                birth_identity: "birth".into(),
            },
        )
        .unwrap_err();
    assert_eq!(
        (error.code, error.reason.as_str()),
        (Code::AuthorityUnavailable, "revoked")
    );
    write_tx.rollback().unwrap();
}

#[test]
fn task_marker_can_precede_association_creation() {
    let (_dir, store, record) = fixture();
    store
        .revoke(&record.incarnation, "cancelled-before-capture")
        .unwrap();
    assert_eq!(store.capture(&record).unwrap_err().reason, "revoked");
}

#[test]
fn recorded_end_cannot_revive_for_existing_candidates_or_future_captures() {
    let (_dir, store, record) = fixture();
    activate(&store, &record);
    store.record_end(&end(&record.launch.authority)).unwrap();
    drop(store.connect().unwrap());
    let restarted = Store::new(store.path());
    let denial = restarted.find_digest(&[7; 32], "run-b").unwrap_err();
    assert_eq!(
        (denial.code, denial.reason.as_str()),
        (Code::ScopeEnded, "ended_previously")
    );
    let mut future = record.clone();
    future.incarnation = "inc-future".into();
    future.task_id = "bash-future".into();
    assert_eq!(
        restarted.capture(&future).unwrap_err().reason,
        "ended_previously"
    );
    assert_eq!(
        restarted
            .activate(&record.incarnation, &[7; 32], "run-a")
            .unwrap_err()
            .reason,
        "ended_previously"
    );
}

#[test]
fn tuple_fence_survives_task_row_cleanup_and_unsigned_epoch_range() {
    let (_dir, store, mut record) = fixture();
    record.launch.authority.scope_epoch = u64::MAX;
    store.capture(&record).unwrap();
    store.record_end(&end(&record.launch.authority)).unwrap();
    let mut conn = store.connect().unwrap();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .unwrap();
    tx.execute("DELETE FROM gh_speech_authorities", []).unwrap();
    tx.commit().unwrap();
    assert_eq!(
        store.capture(&record).unwrap_err().reason,
        "ended_previously"
    );
}

#[test]
fn own_run_memory_miss_cannot_use_the_cold_path() {
    let (_dir, store, record) = fixture();
    activate(&store, &record);
    assert!(store.find_digest(&[7; 32], "run-a").is_err());
    assert_eq!(
        store
            .find_digest(&[7; 32], "run-b")
            .unwrap()
            .record
            .incarnation,
        "inc-a"
    );
}

#[test]
fn invalid_authority_rows_warn_with_the_failed_check_and_no_record_contents() {
    let (_dir, store, record) = fixture();
    let warn = |check, operation: &dyn Fn() -> Refusal| {
        crate::gh_shim_speech::tests::assert_snapshot_warning(
            operation,
            "db::gh_speech::load",
            check,
            serde_json::json!({"incarnation": record.incarnation}),
        );
    };
    warn("authority_row_missing", &|| {
        store.get(&record.incarnation).unwrap_err()
    });
    store.capture(&record).unwrap();
    let conn = store.connect().unwrap();
    conn.execute(
        "UPDATE gh_speech_authorities SET record_json='secret-invalid-json'",
        [],
    )
    .unwrap();
    warn("record_digest_mismatch", &|| {
        store.get(&record.incarnation).unwrap_err()
    });
    conn.execute(
        "UPDATE gh_speech_authorities SET record_digest=?1",
        [blake3::hash(b"secret-invalid-json").as_bytes().as_slice()],
    )
    .unwrap();
    warn("record_decode", &|| {
        store.get(&record.incarnation).unwrap_err()
    });
    let (text, digest) = encoded(&record).unwrap();
    conn.execute(
        "UPDATE gh_speech_authorities SET record_json=?1,record_digest=?2,task_id='different-task'",
        params![text, digest],
    )
    .unwrap();
    warn("task_mismatch", &|| {
        store.get(&record.incarnation).unwrap_err()
    });
}

#[test]
fn invalid_final_gate_warns_with_both_generations_and_never_sends() {
    let (_dir, store, record) = fixture();
    let stored = activate(&store, &record);
    crate::gh_shim_speech::tests::assert_snapshot_warning(
        || match store
            .final_gate(
                &record.incarnation,
                "secret-nonce",
                stored.generation - 1,
                record.policy.as_ref().unwrap(),
                || -> Result<(), Refusal> { panic!("invalid authority must not enqueue a write") },
            )
            .unwrap_err()
        {
            GateError::BeforeSend(refusal) => refusal,
            GateError::AfterSend => panic!("must refuse before sending"),
        },
        "db::gh_speech::validate_gate",
        "authority_generation_mismatch",
        serde_json::json!({"incarnation": record.incarnation, "generation": stored.generation, "expected_generation": stored.generation - 1, "allow_candidate": false}),
    );
}

#[test]
fn execution_seal_is_write_once_and_outer_identity_drift_is_refused() {
    let (_dir, store, record) = fixture();
    store.capture(&record).unwrap();
    let original = ExecutionSeal {
        child_pid: 123,
        child_start_time_ms: 456,
        birth_identity: "original".into(),
    };
    store.seal(&record.incarnation, &original).unwrap();
    assert_eq!(
        store
            .seal(
                &record.incarnation,
                &ExecutionSeal {
                    child_pid: 999,
                    child_start_time_ms: 456,
                    birth_identity: "other".into()
                }
            )
            .unwrap_err()
            .reason,
        "snapshot_invalid"
    );
    assert_eq!(store.get(&record.incarnation).unwrap().phase, "candidate");
    assert_eq!(
        store.get(&record.incarnation).unwrap().record.seal,
        Some(original)
    );
    let conn = store.connect().unwrap();
    conn.execute(
        "UPDATE gh_speech_authorities SET task_id='different-task'",
        [],
    )
    .unwrap();
    assert_eq!(
        store.get(&record.incarnation).unwrap_err().reason,
        "snapshot_invalid"
    );
}

#[test]
fn idempotency_key_is_committed_before_final_begin_and_cannot_change_payload() {
    let (_dir, store, record) = fixture();
    let stored = activate(&store, &record);
    store
        .prepare_request("nonce-a", &record.incarnation, &[3; 32], "expect-a")
        .unwrap();
    assert!(store
        .prepare_request("nonce-a", &record.incarnation, &[4; 32], "expect-b")
        .is_err());
    let called = AtomicBool::new(false);
    store.final_gate(&record.incarnation,"nonce-a",stored.generation,record.policy.as_ref().unwrap(),|| {
        let other=store.connect().unwrap();
        let present:bool=other.query_row("SELECT EXISTS(SELECT 1 FROM gh_speech_requests WHERE request_nonce='nonce-a')",[],|row|row.get(0)).unwrap();
        assert!(present,"a different connection must see the nonce before final-gate commit");
        called.store(true,Ordering::SeqCst);
        Ok(())
    }).unwrap();
    assert!(called.load(Ordering::SeqCst));
}

/// A write needs a start under a list that came with AFT, and the list of the
/// running AFT.
#[test]
fn final_gate_admits_a_write_only_under_lists_that_came_with_aft() {
    let own = crate::gh_shim::command_list::snapshot;
    let mut downloaded = other_list(b"a signed list of an older AFT");
    downloaded.artifact_id = "gh-routing-manifest".into();
    let mut damaged = other_list(b"the list of an older AFT");
    damaged.signed_envelope.push(b' ');
    let older = other_list(b"the list of an older AFT");
    for (start, current, admitted) in [
        (own(), own(), true),
        (older.clone(), own(), true),
        (downloaded.clone(), own(), false),
        (damaged, own(), false),
        (own(), older, false),
        (own(), downloaded, false),
    ] {
        let (_dir, store, mut record) = fixture();
        record.policy = Some(start);
        let stored = activate(&store, &record);
        store
            .prepare_request("nonce-a", &record.incarnation, &[3; 32], "expect-a")
            .unwrap();
        let result = store.final_gate(
            &record.incarnation,
            "nonce-a",
            stored.generation,
            &current,
            || Ok(()),
        );
        match result {
            Ok(()) => assert!(admitted, "{current:?}"),
            Err(GateError::BeforeSend(error)) => {
                assert!(!admitted, "{current:?}");
                assert_eq!(error.reason, "manifest_rollback");
            }
            Err(GateError::AfterSend) => panic!("nothing was sent"),
        }
    }
}

#[test]
fn final_gate_rereads_task_and_scope_state_before_local_admission() {
    for change in ["task", "scope"] {
        let (_dir, store, record) = fixture();
        let stored = activate(&store, &record);
        store
            .prepare_request("nonce-a", &record.incarnation, &[3; 32], "expect-a")
            .unwrap();
        match change {
            "task" => store.revoke(&record.incarnation, "cancelled").unwrap(),
            "scope" => store.record_end(&end(&record.launch.authority)).unwrap(),
            _ => unreachable!(),
        }
        let called = AtomicBool::new(false);
        let result = store.final_gate(
            &record.incarnation,
            "nonce-a",
            stored.generation,
            record.policy.as_ref().unwrap(),
            || {
                called.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        let expected = match change {
            "task" => "revoked",
            "scope" => "ended_previously",
            _ => unreachable!(),
        };
        match result {
            Err(GateError::BeforeSend(error)) => assert_eq!(error.reason, expected, "{change}"),
            result => panic!("{change}: expected {expected}, got {result:?}"),
        }
        assert!(
            !called.load(Ordering::SeqCst),
            "{change} must be checked before admission"
        );
    }
}

#[test]
fn nonholder_child() {
    let Some(path) = std::env::var_os("AFT_TEST_SPEECH_DB_PATH") else {
        return;
    };
    let root = std::path::Path::new(&path).parent().unwrap();
    assert!(crate::cache_location::acquire_speech_serving_lease(root).is_err());
    let store = Store::new(path);
    let result = store.revoke("inc-a", "nonholder-cancel");
    if std::env::var("AFT_TEST_SPEECH_DB_EXPECT").unwrap() == "busy" {
        assert_eq!(result.unwrap_err().reason, "storage_busy");
    } else {
        result.unwrap();
    }
    println!("nonholder-revocation-child-executed");
}

fn revoke_in_other_process(store: &Store, expected: &str) {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "gh_shim_speech::store::tests::nonholder_child",
            "--nocapture",
        ])
        .env("AFT_TEST_SPEECH_DB_PATH", store.path())
        .env("AFT_TEST_SPEECH_DB_EXPECT", expected)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.contains("nonholder-revocation-child-executed"),
        "{stdout}"
    );
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("1 passed"), "{stdout}");
}

#[test]
fn two_process_revocation_committed_first_prevents_gate_admission() {
    let (dir, store, record) = fixture();
    let _holder = crate::cache_location::acquire_speech_serving_lease(dir.path()).unwrap();
    let preflight = activate(&store, &record);
    store
        .prepare_request("nonce-a", &record.incarnation, &[3; 32], "expect-a")
        .unwrap();
    revoke_in_other_process(&store, "committed");
    let admitted = AtomicBool::new(false);
    let result = store.final_gate(
        &record.incarnation,
        "nonce-a",
        preflight.generation,
        record.policy.as_ref().unwrap(),
        || {
            admitted.store(true, Ordering::SeqCst);
            Ok(())
        },
    );
    match result {
        Err(GateError::BeforeSend(error)) => assert_eq!(error.reason, "revoked"),
        result => panic!("expected revoked, got {result:?}"),
    }
    assert!(
        !admitted.load(Ordering::SeqCst),
        "an earlier cross-process revocation commit must prevent admission"
    );
}

#[test]
fn two_process_nonholder_cannot_commit_between_gate_read_and_enqueue() {
    let (dir, store, record) = fixture();
    let _holder = crate::cache_location::acquire_speech_serving_lease(dir.path()).unwrap();
    let preflight = activate(&store, &record);
    store
        .prepare_request("nonce-a", &record.incarnation, &[3; 32], "expect-a")
        .unwrap();
    let admitted = AtomicBool::new(false);
    store
        .final_gate(
            &record.incarnation,
            "nonce-a",
            preflight.generation,
            record.policy.as_ref().unwrap(),
            || {
                // Only this test waits inside the transaction to force a competing writer.
                revoke_in_other_process(&store, "busy");
                admitted.store(true, Ordering::SeqCst);
                Ok(())
            },
        )
        .unwrap();
    assert!(admitted.load(Ordering::SeqCst));
    revoke_in_other_process(&store, "committed");
    assert_eq!(
        store.get(&record.incarnation).unwrap_err().reason,
        "revoked"
    );
}

#[test]
fn legacy_bound_cancel_committed_before_enqueue_is_revoked_without_queueing() {
    let (dir, store, record) = fixture();
    let _holder = crate::cache_location::acquire_speech_serving_lease(dir.path()).unwrap();
    let preflight = activate(&store, &record);
    store
        .prepare_request(
            "legacy-before",
            &record.incarnation,
            &[3; 32],
            "legacy-route",
        )
        .unwrap();
    revoke_in_other_process(&store, "committed");
    let enqueued = AtomicBool::new(false);
    let result = store.final_legacy_gate(
        &record.incarnation,
        "legacy-before",
        preflight.generation,
        record.policy.as_ref().unwrap(),
        "forward-a",
        || {
            enqueued.store(true, Ordering::SeqCst);
            Ok(())
        },
    );
    assert!(
        !enqueued.load(Ordering::SeqCst),
        "an earlier cancellation commit must prevent even local enqueue"
    );
    match result {
        Err(GateError::BeforeSend(error)) => assert_eq!(error.reason, "revoked"),
        result => panic!("expected revoked before enqueue, got {result:?}"),
    }
    assert_eq!(
        store
            .pending_legacy_for_identity(&record.session_id, &record.task_id)
            .unwrap(),
        0
    );
}

#[test]
fn legacy_queue_full_rolls_back_dispatch_without_erasing_prepared_nonce() {
    let (_dir, store, record) = fixture();
    let stored = activate(&store, &record);
    store
        .prepare_request("legacy-full", &record.incarnation, &[3; 32], "legacy-route")
        .unwrap();
    let result: Result<(), GateError> = store.final_legacy_gate(
        &record.incarnation,
        "legacy-full",
        stored.generation,
        record.policy.as_ref().unwrap(),
        "forward-a",
        || {
            Err(Refusal::new(
                Code::AuthorityUnavailable,
                "dispatch_queue_full",
            ))
        },
    );
    match result {
        Err(GateError::BeforeSend(error)) => assert_eq!(error.reason, "dispatch_queue_full"),
        result => panic!("expected dispatch_queue_full, got {result:?}"),
    }
    assert_eq!(
        store
            .legacy_dispatch_status("legacy-full", &record.incarnation, &[3; 32])
            .unwrap(),
        None
    );
    let conn = store.connect().unwrap();
    let prepared: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM gh_speech_requests WHERE request_nonce='legacy-full'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(prepared, 1);
}

#[test]
fn legacy_enqueue_survives_consumer_loss_as_unknown_and_does_not_enqueue_twice() {
    let (_dir, store, record) = fixture();
    let stored = activate(&store, &record);
    store
        .prepare_request(
            "legacy-crash",
            &record.incarnation,
            &[3; 32],
            "legacy-route",
        )
        .unwrap();
    store
        .final_legacy_gate(
            &record.incarnation,
            "legacy-crash",
            stored.generation,
            record.policy.as_ref().unwrap(),
            "forward-a",
            || Ok(()),
        )
        .unwrap();
    let restarted = Store::new(store.path());
    assert_eq!(
        restarted
            .legacy_dispatch_status("legacy-crash", &record.incarnation, &[3; 32])
            .unwrap(),
        Some(LegacyDispatchStatus::Queued)
    );
    let second: Result<(), GateError> = restarted.final_legacy_gate(
        &record.incarnation,
        "legacy-crash",
        stored.generation,
        record.policy.as_ref().unwrap(),
        "forward-b",
        || panic!("an unknown old dispatch cannot be blindly resent"),
    );
    assert!(matches!(second, Err(GateError::AfterSend)));
}

#[tokio::test]
async fn starting_speech_preserves_queued_write_outcome_warning() {
    use crate::gh_shim_relay::{self, GhRelay, RelayCall, RouteScopes, BOT_REQUEST_OPERATION};
    let (dir, store, record) = fixture();
    let stored = activate(&store, &record);
    let ticket = "0123456789abcdef0123456789abcdef";
    let digest = crate::gh_shim_ticket::speech_digest(ticket).unwrap();
    store
        .connect()
        .unwrap()
        .execute(
            "UPDATE gh_speech_authorities SET ticket_digest=?1 WHERE incarnation=?2",
            params![digest.as_slice(), record.incarnation],
        )
        .unwrap();
    let params = serde_json::json!({"ticket": ticket, "request_nonce": "during-startup", "request": {"repository":"fixture/test", "action":"comment"}});
    let payload = blake3::derive_key(
        "aft-gh-bound-request-v1",
        &serde_json::to_vec(&params["request"]).unwrap(),
    );
    store
        .prepare_request("during-startup", &record.incarnation, &payload, "fixture")
        .unwrap();
    store
        .final_legacy_gate(
            &record.incarnation,
            "during-startup",
            stored.generation,
            record.policy.as_ref().unwrap(),
            "forward-a",
            || Ok(()),
        )
        .unwrap();
    let mut routes = RouteScopes::default();
    routes.speech_starting = true;
    let relay = GhRelay::new(dir.path().join("unused-connection.json"));
    for (path, message) in [
        (store.path().to_path_buf(), "this GitHub write was already queued and its outcome cannot be confirmed; do not repeat it with a new request key"),
        (dir.path().join("read-fails.db"), "AFT could not check this GitHub write's prior dispatch state; do not repeat it with a new request key"),
    ] {
        routes.speech_startup_store = Some(path);
        let reply = gh_shim_relay::relay(&relay.transport, RelayCall { operation: BOT_REQUEST_OPERATION, params: &params, first_party: true, route_scopes: &routes }, &|_| {}).await;
        assert_eq!(reply.data["refusal_code"], "outcome_unknown");
        assert_eq!(reply.data["message"], message);
    }
}

#[test]
fn legacy_cancel_after_enqueue_keeps_the_unsettled_dispatch_visible() {
    let (dir, store, record) = fixture();
    let _holder = crate::cache_location::acquire_speech_serving_lease(dir.path()).unwrap();
    let stored = activate(&store, &record);
    store
        .prepare_request(
            "legacy-after",
            &record.incarnation,
            &[3; 32],
            "legacy-route",
        )
        .unwrap();
    store
        .final_legacy_gate(
            &record.incarnation,
            "legacy-after",
            stored.generation,
            record.policy.as_ref().unwrap(),
            "forward-a",
            || Ok(()),
        )
        .unwrap();
    revoke_in_other_process(&store, "committed");
    assert_eq!(
        store.get(&record.incarnation).unwrap_err().reason,
        "revoked"
    );
    assert_eq!(
        store
            .pending_legacy_for_identity(&record.session_id, &record.task_id)
            .unwrap(),
        1
    );
    store
        .settle_legacy_dispatch("legacy-after", &record.incarnation, "forward-a")
        .unwrap();
    assert_eq!(
        store
            .pending_legacy_for_identity(&record.session_id, &record.task_id)
            .unwrap(),
        0
    );
}

fn record_bytes(store: &Store, incarnation: &str) -> i64 {
    store
        .connect()
        .unwrap()
        .query_row(
            "SELECT length(record_json) FROM gh_speech_authorities WHERE incarnation=?1",
            [incarnation],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn revocation_drops_the_start_policy_copy_and_keeps_what_refusals_read() {
    let (_dir, store, mut record) = fixture();
    // A manifest-sized envelope. The record stores each byte as a JSON number,
    // so 20 KiB of envelope becomes most of the record.
    record.policy = Some(other_list(&vec![0xA5; 20 * 1024]));
    let active = activate(&store, &record);
    // Older AFT versions kept it there.
    keep_list_inside(&store, &active.record);
    assert!(record_bytes(&store, &record.incarnation) > 60 * 1024);

    store.revoke(&record.incarnation, "terminal").unwrap();

    let stripped = record_bytes(&store, &record.incarnation);
    assert!(stripped < 2 * 1024, "revoked record is {stripped} bytes");
    let conn = store.connect().unwrap();
    // The digest and the identity columns still verify.
    let revoked = load(&conn, &record.incarnation).unwrap();
    assert_eq!(revoked.phase, "revoked");
    assert_eq!(revoked.generation, active.generation + 1);
    assert_eq!(revoked.ticket_digest, active.ticket_digest);
    let mut expected = active.record.clone();
    expected.policy = None;
    assert_eq!(revoked.record, expected, "only the policy copy is dropped");
    assert_eq!(
        store.get(&record.incarnation).unwrap_err().reason,
        "revoked"
    );
    assert_eq!(
        store.find_digest(&[7; 32], "run-b").unwrap_err().reason,
        "revoked"
    );
    store.revoke(&record.incarnation, "terminal").unwrap();
    assert_eq!(
        load(&conn, &record.incarnation).unwrap().generation,
        revoked.generation,
        "revoking twice changes nothing"
    );
}

#[test]
fn revocation_of_an_unreadable_record_still_marks_it_revoked() {
    let (_dir, store, record) = fixture();
    store.capture(&record).unwrap();
    store
        .connect()
        .unwrap()
        .execute(
            "UPDATE gh_speech_authorities SET record_json='not-json'",
            [],
        )
        .unwrap();
    store.revoke(&record.incarnation, "cancelled").unwrap();
    let (phase, text): (String, String) = store
        .connect()
        .unwrap()
        .query_row(
            "SELECT phase,record_json FROM gh_speech_authorities WHERE incarnation=?1",
            [&record.incarnation],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!((phase.as_str(), text.as_str()), ("revoked", "not-json"));
}

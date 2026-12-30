use super::*;
use crate::{
    access_policy::{AccessGrant, AccessOperation, GrantKind},
    db::{self, access_asks as asks, access_grants::ScopeKey, program_grants},
};
use aft_base::private_storage;
use std::{
    fs,
    io::{BufWriter, Write},
    time::Instant,
};

fn provider(value: bool) {
    ledger::PROVIDER_FOR_TEST.with(|flag| flag.set(Some(value)));
}

fn open(path: &Path) -> db::TrackedConnection {
    db::open(path).unwrap()
}

fn reopen(path: &Path) -> db::TrackedConnection {
    let db = open(path);
    repair_on_open(&db, path, |_, _| HashMap::new()).unwrap();
    db
}

fn key(call_key: &str) -> ledger::Key {
    ledger::Key {
        carrier: "direct".into(),
        call_key: call_key.into(),
    }
}

fn launch(conn: &Connection, key: &ledger::Key, effect: impl FnOnce()) -> ledger::Admission {
    let admission =
        ledger::admit(conn, key, "digest", None, ledger::State::DispatchStarted).unwrap();
    if matches!(admission, ledger::Admission::New) {
        effect();
    }
    admission
}

#[test]
fn restored_database_does_not_restore_revoked_grants_or_used_once_answers_or_rerun_a_call() {
    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let backup = dir.path().join("old.db");
    let scope = ScopeKey {
        owner: "direct".into(),
        scope_ref: "s".into(),
        epoch: 1,
    };
    let ask = AskKey {
        scope: scope.clone(),
        args_hash: "hash".into(),
    };
    let grant = AccessGrant {
        path: dir.path().join("private.txt"),
        kind: GrantKind::File,
        operation: AccessOperation::Read,
    };
    let id = {
        let db = open(&path);
        asks::open(
            &db,
            &ask,
            "ask",
            &serde_json::json!({}),
            &serde_json::json!({}),
            &grant,
            1,
        )
        .unwrap();
        program_grants::insert(
            &db,
            &program_grants::NewGrant {
                project_root: dir.path(),
                project_id: None,
                worktrees: &[],
                programs: &[dir.path().join("tool")],
                card_ref: "card",
                scope: &scope,
                holder: &db::access_grant_rows::GrantHolder::Agent { agent_id: None },
            },
        )
        .unwrap()
    };
    fs::copy(&path, &backup).unwrap();
    let call = key("call");
    let ran = dir.path().join("ran-once");
    let original_event = {
        let db = open(&path);
        assert!(program_grants::revoke(&db, &id).unwrap());
        let holder = asks::new_holder();
        assert!(asks::claim(&db, &ask, "ask", &holder).unwrap().is_some());
        assert!(asks::consume(&db, &ask, &holder).unwrap());
        launch(&db, &call, || fs::write(&ran, b"once").unwrap());
        assert_eq!(sequence(&db).unwrap(), 4);
        ledger::get(&db, &call).unwrap().unwrap().event_id
    };

    let db = reopen(&path);
    let original = ledger::get(&db, &call).unwrap().unwrap();
    assert_eq!(original.state, ledger::State::DispatchStarted);
    assert_eq!(original.event_id, original_event);
    drop(db);

    fs::copy(&backup, &path).unwrap();
    let db = reopen(&path);
    assert!(!program_grants::exists(&db, &id).unwrap());
    assert!(asks::claim(&db, &ask, "ask", &asks::new_holder())
        .unwrap()
        .is_none());
    assert_ne!(
        ledger::get(&db, &call).unwrap().unwrap().event_id,
        original.event_id
    );
    ledger::recover(&db).unwrap();
    let ledger::Admission::Repeat(row) =
        launch(&db, &call, || panic!("a recovered key dispatched again"))
    else {
        panic!("no saved result")
    };
    assert_eq!(row.outcome.as_deref(), Some("unknown"));
    assert_eq!(fs::read(&ran).unwrap(), b"once");
    assert_eq!(sequence(&db).unwrap(), 4);

    let second = key("second");
    launch(&db, &second, || {});
    assert_eq!(sequence(&db).unwrap(), 5);
    drop(db);
    fs::copy(&backup, &path).unwrap();
    let db = reopen(&path);
    assert_eq!(sequence(&db).unwrap(), 5);
    assert!(ledger::get(&db, &second).unwrap().is_some());
    assert!(!program_grants::exists(&db, &id).unwrap());
}

#[test]
fn door_grants_revoke_survives_restoring_the_database() {
    use crate::db::door_grants;

    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let backup = dir.path().join("before-revoke.db");
    let program = dir.path().join("vercel");
    let id = door_grants::insert(
        &open(&path),
        &door_grants::NewGrant {
            project_root: dir.path(),
            project_id: None,
            worktrees: &[],
            found_path: &program,
            pin: &door_grants::Pin {
                name: "vercel".into(),
                resolved_path: program.as_os_str().to_owned(),
                sha256: [7; 32],
                file: door_grants::FileIdentity {
                    device: 1,
                    inode: 2,
                    size: 3,
                    modified: (4, 5),
                    changed: (6, 7),
                },
            },
            card_ref: "el_door",
        },
    )
    .unwrap();
    fs::copy(&path, &backup).unwrap();
    let (result, compaction) = door_grants::revoke_committed(&open(&path), &id).unwrap();
    assert!(matches!(result, db::access_grant_rows::Revoke::Revoked(())));
    finish_revocation(compaction);

    fs::copy(&backup, &path).unwrap();
    assert!(door_grants::exists(&open(&path), &id).unwrap());
    assert!(!door_grants::exists(&reopen(&path), &id).unwrap());
}

#[test]
fn standalone_neither_repairs_nor_adds_journal_records() {
    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    drop(open(&path));
    let backup = dir.path().join("backup");
    fs::copy(&path, &backup).unwrap();
    launch(&open(&path), &key("provider"), || {});
    fs::copy(&backup, &path).unwrap();

    provider(false);
    let db = reopen(&path);
    assert!(ledger::get(&db, &key("provider")).unwrap().is_none());
    let file = dir.path().join(FILE_NAMES[0]);
    let journal = fs::read(&file).unwrap();
    launch(&db, &key("standalone"), || {});
    assert_eq!(sequence(&db).unwrap(), 0);
    assert_eq!(fs::read(&file).unwrap(), journal);
}

#[test]
fn restored_database_reapplies_local_and_remote_folder_revokes_by_id() {
    use crate::db::{access_grants, remote_grant_rows as remote};
    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let backup = dir.path().join("prior.db");
    let scope = ScopeKey {
        owner: "direct".into(),
        scope_ref: "s".into(),
        epoch: 1,
    };
    let folder = dir.path().join("private-folder");
    fs::create_dir(&folder).unwrap();
    let grant = AccessGrant {
        path: folder.clone(),
        kind: GrantKind::Subtree,
        operation: AccessOperation::Read,
    };
    let id = {
        let db = open(&path);
        access_grants::register_scope(&db, &scope, None, &Default::default()).unwrap();
        access_grants::insert(&db, &scope, &grant).unwrap();
        remote::save(
            &db,
            &remote::Key {
                pairing_id: "pair".into(),
                caller_id: "caller".into(),
                project_id: "project".into(),
                root_kind: "worktree",
                root_key: "root".into(),
            },
            folder.to_str().unwrap(),
            remote::Mode::Read,
            "private-label",
            "card",
        )
        .unwrap()
    };
    fs::copy(&path, &backup).unwrap();
    {
        let db = open(&path);
        assert_eq!(
            access_grants::revoke(&db, &scope, &crate::policy_path::policy_path(&folder)).unwrap(),
            1
        );
        assert!(remote::revoke(&db, &id).unwrap());
    }
    fs::copy(&backup, &path).unwrap();
    let db = reopen(&path);
    assert!(access_grants::list(&db, &scope).unwrap().is_empty());
    assert!(!remote::exists(&db, &id).unwrap());
    let file = dir.path().join(FILE_NAMES[2]);
    let journal = fs::read_to_string(&file).unwrap();
    assert!(!journal.contains("private-folder") && !journal.contains("private-label"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(file).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
}

#[test]
fn restored_database_replays_a_withdrawal_even_when_its_commit_was_interrupted() {
    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let backup = dir.path().join("before.db");
    let db = open(&path);
    let id = program_grants::insert(
        &db,
        &program_grants::NewGrant {
            project_root: dir.path(),
            project_id: None,
            worktrees: &[],
            programs: &[dir.path().join("tool")],
            card_ref: "card",
            scope: &ScopeKey {
                owner: "direct".into(),
                scope_ref: "s".into(),
                epoch: 1,
            },
            holder: &db::access_grant_rows::GrantHolder::Agent { agent_id: None },
        },
    )
    .unwrap();
    db.execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
        .unwrap();

    // Let the deletion succeed inside its transaction but force commit to fail.
    db.execute_batch(
        "CREATE TABLE block_commit (id TEXT REFERENCES program_grants(id)
                      DEFERRABLE INITIALLY DEFERRED)",
    )
    .unwrap();
    db.execute("INSERT INTO block_commit VALUES (?1)", [&id])
        .unwrap();
    let error = program_grants::revoke(&db, &id).unwrap_err();
    assert_eq!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    assert!(program_grants::exists(&db, &id).unwrap());
    drop(db);

    fs::copy(&backup, &path).unwrap();
    let db = reopen(&path);
    assert!(!program_grants::exists(&db, &id).unwrap());
}

fn fixture_line(seq: i64, key: &str) -> Line {
    Line {
        seq,
        at: ledger::now_ms(),
        change: Change::Call {
            carrier: "direct".into(),
            key: key.into(),
            digest: "digest".into(),
            scope: None,
            approved_event: None,
        },
    }
}

#[test]
fn restored_permission_wait_reports_unknown_only_for_the_approved_call() {
    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let backup = dir.path().join("before.db");
    let effect = dir.path().join("edited");
    let approved = key("approved-change");
    let waiting = key("waiting-change");
    let db = open(&path);
    let scope = ledger::ScopeIdentity {
        owner: "reserved:prefrontal".into(),
        scope_ref: "run-1".into(),
        scope_epoch: 1,
    };
    let admit = |db: &Connection, key| {
        ledger::admit(
            db,
            key,
            "digest",
            Some(&scope),
            ledger::State::DispatchStarted,
        )
        .unwrap()
    };
    for key in [&approved, &waiting] {
        assert!(matches!(admit(&db, key), ledger::Admission::New));
        assert!(
            ledger::hold_permission(&db, key, br#"{"held":{"reason":"consent"}}"#, true).unwrap()
        );
    }
    let event = ledger::get(&db, &approved).unwrap().unwrap().event_id;
    db.execute("VACUUM INTO ?1", [backup.to_str().unwrap()])
        .unwrap();
    assert!(ledger::begin_approved(&db, &approved).unwrap());
    fs::write(&effect, "done").unwrap();
    let ok = ledger::RecordedFrame {
        ty: subc_protocol::FrameType::Response,
        body: br#"{"content":[],"isError":false}"#.to_vec(),
    };
    assert!(ledger::settle(&db, &approved, &ok, "ok", None, ledger::now_ms()).unwrap());
    drop(db);

    fs::copy(&backup, &path).unwrap();
    let db = reopen(&path);
    ledger::recover(&db).unwrap();
    let ledger::Admission::Repeat(row) = admit(&db, &approved) else {
        panic!("lost the approved call")
    };
    assert_eq!(fs::read_to_string(effect).unwrap(), "done");
    assert_eq!(row.event_id, event);
    assert_eq!(row.outcome.as_deref(), Some("outcome_unknown"));
    assert_eq!(row.frame.unwrap().body, ledger::unknown_held_result().body);
    let row = ledger::get(&db, &waiting).unwrap().unwrap();
    assert_eq!(row.outcome.as_deref(), Some("not_started"));
}

#[test]
fn legacy_call_reader_accepts_an_approval_record() {
    #[derive(Deserialize)]
    struct LegacyLine {
        seq: i64,
        at: i64,
        #[serde(flatten)]
        change: LegacyChange,
    }
    #[derive(Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum LegacyChange {
        Call {
            carrier: String,
            key: String,
            digest: String,
            scope: Option<ledger::ScopeIdentity>,
        },
    }

    let mut line = fixture_line(1, "approved");
    let Change::Call { approved_event, .. } = &mut line.change else {
        unreachable!()
    };
    *approved_event = Some("event".into());
    let encoded = serde_json::to_string(&line).unwrap();
    assert!(encoded.contains(r#""approved_event":"event""#));
    let decoded: LegacyLine = serde_json::from_str(&encoded).unwrap();
    let LegacyChange::Call {
        carrier,
        key,
        digest,
        scope,
    } = decoded.change;
    assert_eq!(decoded.seq, line.seq);
    assert_eq!(decoded.at, line.at);
    assert_eq!(
        (carrier.as_str(), key.as_str(), digest.as_str()),
        ("direct", "approved", "digest")
    );
    assert!(scope.is_none());
}

#[test]
fn repairs_lines_before_and_after_damage_in_both_call_files() {
    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let mut stale = fixture_line(1, "stale");
    stale.at -= ledger::RETENTION_MS + 1_000;
    let open = |name| {
        private_storage::options()
            .create(true)
            .append(true)
            .open(dir.path().join(name))
            .unwrap()
    };
    let mut previous = open(FILE_NAMES[1]);
    for line in [stale, fixture_line(2, "previous")] {
        writeln!(previous, "{}", serde_json::to_string(&line).unwrap()).unwrap();
    }
    drop(previous);
    let mut current = open(FILE_NAMES[0]);
    writeln!(
        current,
        "{}",
        serde_json::to_string(&fixture_line(3, "before")).unwrap()
    )
    .unwrap();
    writeln!(current, "{{invalid").unwrap();
    writeln!(
        current,
        "{}",
        serde_json::to_string(&fixture_line(4, "after")).unwrap()
    )
    .unwrap();
    drop(current);
    let db = reopen(&path);
    assert_eq!(sequence(&db).unwrap(), 4);
    assert!(ledger::get(&db, &key("stale")).unwrap().is_none());
    for call in ["previous", "before", "after"] {
        assert!(
            ledger::get(&db, &key(call)).unwrap().is_some(),
            "lost {call}"
        );
    }
}

#[test]
fn a_full_journal_drops_used_answers_before_withdrawn_permissions() {
    let dir = tempfile::tempdir().unwrap();
    let withdrawn = |id: &str| Change::Revoke {
        table: GrantTable::Program,
        id: id.into(),
    };
    let mut file = fs::File::create(dir.path().join("aft.db-journal-authority")).unwrap();
    let line = |seq, change| serde_json::to_string(&Line { seq, at: 1, change }).unwrap();
    writeln!(file, "{}", line(1, withdrawn("oldest"))).unwrap();
    for seq in 2..=10_000 {
        let used = Change::Claim {
            owner: "direct".into(),
            scope_ref: "s".into(),
            epoch: 1,
            args_hash: seq.to_string(),
        };
        writeln!(file, "{}", line(seq, used)).unwrap();
    }
    drop(file);

    let newest = Line {
        seq: 10_001,
        at: 1,
        change: withdrawn("newest"),
    };
    assert!(files::append_revocation(dir.path(), &newest).unwrap());
    let authority = dir.path().join(FILE_NAMES[2]);
    assert_eq!(
        fs::read_to_string(&authority)
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .count(),
        10_001
    );
    files::compact_authority(dir.path()).unwrap();
    assert_eq!(
        fs::read_to_string(authority)
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .count(),
        7_500
    );

    let kept = files::read_at_start(dir.path());
    let ids: Vec<_> = kept
        .iter()
        .filter_map(|line| match &line.change {
            Change::Revoke { id, .. } => Some(id.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(ids, ["oldest", "newest"]);
    assert_eq!(kept.len(), 7_500);
    // The newest of the used answers stay.
    assert_eq!(kept[1].seq, 2_503);
}

/// Records `line` as if it were `at` now: the hour of a file without one in
/// its name is that of its last write.
fn append_call_then(dir: &Path, line: &Line, at: i64, limit: u64) {
    files::append_call_at(dir, line, at, limit).unwrap();
    let written = std::time::UNIX_EPOCH + std::time::Duration::from_millis(at as u64);
    let file = fs::OpenOptions::new()
        .append(true)
        .open(dir.join(FILE_NAMES[0]));
    file.unwrap().set_modified(written).unwrap();
}

#[cfg(windows)]
#[test]
fn rotation_keeps_recording_while_a_windows_reader_holds_the_file() {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let now = ledger::now_ms();
    let hold = |path: &Path| {
        fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .unwrap()
    };
    let expired = now - ledger::RETENTION_MS - files::HOUR_MS;
    let old = files::call_hour_path(dir.path(), expired.div_euclid(files::HOUR_MS));
    fs::write(&old, "").unwrap();
    let last_hour = now - files::HOUR_MS;
    append_call_then(dir.path(), &fixture_line(1, "first"), last_hour, u64::MAX);
    let held = (hold(&old), hold(&dir.path().join(FILE_NAMES[0])));
    files::append_call_at(dir.path(), &fixture_line(2, "second"), now, u64::MAX).unwrap();
    assert!(old.exists());
    let db = reopen(&path);
    assert!(ledger::get(&db, &key("second")).unwrap().is_some());
    drop(held);
    let next_hour = now + files::HOUR_MS;
    files::append_call_at(dir.path(), &fixture_line(3, "third"), next_hour, u64::MAX).unwrap();
    assert!(!old.exists());
    assert!(dir.path().join(FILE_NAMES[1]).exists());
}

#[test]
fn an_older_version_finds_the_calls_of_the_last_two_busy_hours() {
    let dir = tempfile::tempdir().unwrap();
    let now = ledger::now_ms();
    for (seq, hours_ago) in [(1, 9), (2, 9), (3, 5), (4, 1), (5, 0), (6, 0)] {
        let at = now - hours_ago * files::HOUR_MS;
        append_call_then(dir.path(), &fixture_line(seq, "call"), at, u64::MAX);
    }
    // The names that AFT up to 0.77.4 reads after an undone update.
    let seqs = |name: &str| -> Vec<i64> {
        let text = fs::read_to_string(dir.path().join(name)).unwrap();
        let lines = text.lines().filter(|line| !line.is_empty());
        lines
            .map(|line| serde_json::from_str::<Line>(line).unwrap().seq)
            .collect()
    };
    assert_eq!(seqs("aft.db-journal-calls.previous"), [4]);
    assert_eq!(seqs("aft.db-journal-calls"), [5, 6]);
    let kept = files::read_at_start(dir.path());
    assert_eq!(
        kept.iter().map(|line| line.seq).collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6]
    );
}

#[test]
fn two_files_of_the_same_hour_are_both_kept() {
    let dir = tempfile::tempdir().unwrap();
    let hour = ledger::now_ms().div_euclid(files::HOUR_MS);
    let write = |path: PathBuf, seq| {
        let mut text = vec![b'\n'];
        serde_json::to_writer(&mut text, &fixture_line(seq, "call")).unwrap();
        fs::write(&path, text).unwrap();
        let written = (hour - 3) * files::HOUR_MS;
        let written = std::time::UNIX_EPOCH + std::time::Duration::from_millis(written as u64);
        let file = fs::OpenOptions::new().append(true).open(path);
        file.unwrap().set_modified(written).unwrap();
    };
    // An older version starts a new file by size, so both can end in one hour.
    write(files::call_hour_path(dir.path(), hour - 3), 1);
    write(dir.path().join(FILE_NAMES[1]), 2);
    write(dir.path().join(FILE_NAMES[0]), 3);
    let at = hour * files::HOUR_MS;
    append_call_then(dir.path(), &fixture_line(4, "call"), at, u64::MAX);
    let kept = files::read_at_start(dir.path());
    assert_eq!(
        kept.iter().map(|line| line.seq).collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
}

#[test]
fn restored_database_retains_calls_across_hours_and_expires_old_segments() {
    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let backup = dir.path().join("before.db");
    drop(open(&path));
    fs::copy(&path, &backup).unwrap();

    let now = ledger::now_ms();
    let hours_ago = |hours| now - hours * files::HOUR_MS;
    let mut seq = 0;
    for (hours, call) in [(25, "expired"), (23, "first"), (11, "middle"), (0, "last")] {
        seq += 1;
        let at = hours_ago(hours);
        let mut line = fixture_line(seq, call);
        line.at = at;
        append_call_then(dir.path(), &line, at, u64::MAX);
    }
    assert!(!files::call_hour_path(dir.path(), hours_ago(25).div_euclid(files::HOUR_MS)).exists());
    fs::copy(&backup, &path).unwrap();
    let db = reopen(&path);
    ledger::recover(&db).unwrap();
    assert!(ledger::get(&db, &key("expired")).unwrap().is_none());
    for name in ["first", "middle", "last"] {
        let ledger::Admission::Repeat(row) = launch(&db, &key(name), || panic!("{name} ran twice"))
        else {
            panic!("lost {name}")
        };
        assert_eq!(row.outcome.as_deref(), Some("unknown"));
    }
}

#[test]
fn call_journal_size_limit_evicts_oldest_segment_then_rolls_active_hour() {
    let dir = tempfile::tempdir().unwrap();
    let hour = ledger::now_ms().div_euclid(files::HOUR_MS);
    let first = fixture_line(1, "first");
    let bytes = |line| serde_json::to_vec(line).unwrap().len() as u64 + 1;
    let limit = bytes(&first) * 2;
    let append =
        |line: &Line, hour| append_call_then(dir.path(), line, hour * files::HOUR_MS, limit);
    let kept = || {
        files::read_at_start(dir.path())
            .into_iter()
            .map(|line| line.seq)
            .collect::<Vec<_>>()
    };

    append(&first, hour - 1);
    append(&fixture_line(2, "later"), hour);
    assert_eq!(kept(), [1, 2]);
    append(&fixture_line(3, "third"), hour);
    assert_eq!(kept(), [2, 3]);
    append(&fixture_line(4, "newer"), hour);
    assert_eq!(kept(), [4]);
}

#[test]
#[ignore = "manual release-build timing of a day of journal recovery"]
fn measures_restored_start_with_a_day_of_calls() {
    let mode = std::env::var("AFT_JOURNAL_TIMING_CASE").unwrap_or_else(|_| "day".into());
    let (segments, calls_per_segment) = match mode.as_str() {
        "legacy-one" => (1, 28_115),
        "legacy-two" => (2, 28_096),
        "day" => (24, 12_216),
        _ => panic!("unknown journal timing case {mode}"),
    };
    provider(true);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aft.db");
    let backup = dir.path().join("backup.db");
    drop(open(&path));
    fs::copy(&path, &backup).unwrap();

    let now = ledger::now_ms();
    let mut bytes = 0;
    for (index, hours_ago) in (0..segments).rev().enumerate() {
        let at = now - hours_ago * files::HOUR_MS;
        let segment = if mode == "day" {
            files::call_hour_path(dir.path(), at.div_euclid(files::HOUR_MS))
        } else {
            dir.path().join(if hours_ago == 0 {
                FILE_NAMES[0]
            } else {
                FILE_NAMES[1]
            })
        };
        let mut output = BufWriter::new(fs::File::create(&segment).unwrap());
        for offset in 0..calls_per_segment {
            let i = index as i64 * calls_per_segment + offset;
            let line = Line {
                seq: i + 1,
                at,
                change: Change::Call {
                    carrier: "reserved:broca".into(),
                    key: format!("{:032x}:{}", i / 500, i % 500),
                    digest: "a".repeat(64),
                    scope: Some(ledger::ScopeIdentity {
                        owner: "reserved:prefrontal".into(),
                        scope_ref: format!("worker-{:032x}", i / 500),
                        scope_epoch: 1,
                    }),
                    approved_event: None,
                },
            };
            output.write_all(b"\n").unwrap();
            serde_json::to_writer(&mut output, &line).unwrap();
        }
        output.flush().unwrap();
        bytes += fs::metadata(segment).unwrap().len();
    }

    fs::copy(&backup, &path).unwrap();
    let start = Instant::now();
    let db = reopen(&path);
    let repair = start.elapsed();
    let calls = segments * calls_per_segment;
    println!("{calls} calls, {bytes} bytes: open and journal repair {repair:?}");
    ledger::recover(&db).unwrap();
    let total = start.elapsed();
    assert_eq!(sequence(&db).unwrap(), calls);
    let recovered: i64 = db
        .query_row(
            "SELECT count(*) FROM call_ledger WHERE state='Settled'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(recovered, calls);
    println!("Including ledger recovery: {total:?}");
    drop(db);
    let start = Instant::now();
    let db = reopen(&path);
    ledger::recover(&db).unwrap();
    println!(
        "Ordinary reopen with journal cursor current: {:?}",
        start.elapsed()
    );
}

#[test]
fn measures_admission_on_disk() {
    const CALLS: usize = 6_000;
    fn measure(enabled: bool, calls: &[ledger::Key]) -> f64 {
        provider(enabled);
        let dir = tempfile::tempdir().unwrap();
        let db = open(&dir.path().join("aft.db"));
        let start = Instant::now();
        for key in calls {
            launch(&db, key, || {});
        }
        start.elapsed().as_secs_f64() * 1_000_000.0 / calls.len() as f64
    }
    let calls: Vec<_> = (0..CALLS)
        .map(|id| key(&format!("tool-key-{id}")))
        .collect();
    let (_, mut overhead) = (0..3).map(|_| {
        let plain = measure(false, &calls);
        let journal = measure(true, &calls);
        println!("{CALLS} admissions per run: plain {plain:.2} us/call, journal {journal:.2} us/call");
        (plain, journal - plain)
    }).unzip::<_, _, Vec<_>, Vec<_>>();
    overhead.sort_by(f64::total_cmp);
    println!("Median journal overhead: {:.2} us/call", overhead[1]);
}
